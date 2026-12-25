//! Wired Workbench RPC handlers: pin.toggle, job.*, daemon.*, ledger.*, session.fork,
//! plus shared store helpers for run_code `h.history` and `h.ledger`.

use std::collections::{HashMap, HashSet};

use harness_context::LedgerNoteEntry;
use harness_tools::daemon::{DaemonLogsOptions, DaemonStartOptions, DaemonStatus};
use harness_tools::{JobRecord, ToolsError};
use harness_types::events::{ContextActivationReason, PinTargetKind};
use harness_types::{JobId, SessionId};
use serde::Deserialize;
use serde_json::{json, Value};

use super::persistence::{lookup_dedupe, lookup_dedupe_async, runtime_rpc_error};
use super::*;

#[derive(Deserialize)]
struct PinToggleRequest {
    session_id: String,
    #[serde(default)]
    expected_seq: Option<String>,
    target_kind: PinTargetKind,
    target_id: String,
    pinned: bool,
}

fn valid_id(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256
}

fn valid_note_kind(kind: &str) -> bool {
    matches!(
        kind,
        "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice"
    )
}

fn valid_note_status(status: &str) -> bool {
    matches!(
        status,
        "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence"
    )
}

fn parse_optional_u64_or_str(val: &Value) -> Result<Option<u64>> {
    match val {
        Value::Null => Ok(None),
        Value::Number(n) => n.as_u64().map(Some).ok_or_else(Error::invalid),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed.parse::<u64>().map(Some).map_err(|_| Error::invalid())
            }
        }
        _ => Err(Error::invalid()),
    }
}

/// Resolve a `ledger.update` / `h.ledger` upsert payload into a full `LedgerNoteEntry`.
/// When `note_id` matches an existing `ledger_note` row for `session_id`, omitted fields
/// (`content`, `kind`, `task_key`, `status`, `evidence_seq`, `is_pinned`) are preserved
/// from the existing row; non-empty `content` is only required when creating a new note.
fn build_ledger_upsert_note(
    store: &Store,
    session_id: &str,
    params: &Value,
    accept_tool_aliases: bool,
) -> Result<LedgerNoteEntry> {
    let raw_note_id = params
        .get("note_id")
        .or_else(|| if accept_tool_aliases { params.get("id") } else { None });
    let explicit_note_id = match raw_note_id {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) if valid_id(s) => Some(s.clone()),
        Some(_) => return Err(Error::invalid()),
    };

    let existing: Option<LedgerNoteEntry> = if let Some(ref nid) = explicit_note_id {
        let sid_q = session_id.to_owned();
        let nid_q = nid.clone();
        store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, kind, task_key, status, content, evidence_seq, is_pinned
                 FROM ledger_note WHERE session_id=?1 AND id=?2",
            )?;
            let mut rows = q.query((&sid_q, &nid_q))?;
            Ok(if let Some(r) = rows.next()? {
                Some(LedgerNoteEntry {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    task_key: r.get(2)?,
                    status: r.get(3)?,
                    content: r.get(4)?,
                    evidence_seq: r.get::<_, Option<i64>>(5)?.and_then(|v| u64::try_from(v).ok()),
                    is_pinned: r.get::<_, i64>(6)? != 0,
                })
            } else {
                None
            })
        })?
    } else {
        None
    };

    let note_id = explicit_note_id.unwrap_or_else(|| {
        format!(
            "note_{}",
            auth::random_secret().unwrap_or_else(|_| auth::now_ms().to_string())
        )
    });

    let raw_content = params
        .get("content")
        .or_else(|| if accept_tool_aliases { params.get("text") } else { None });
    let content = match raw_content {
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 32 * 1024)
            .ok_or_else(Error::invalid)?
            .to_owned(),
        None => existing
            .as_ref()
            .map(|e| e.content.clone())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(Error::invalid)?,
    };

    let kind = match params.get("kind") {
        Some(Value::Null) | None => existing
            .as_ref()
            .map(|e| e.kind.clone())
            .unwrap_or_else(|| "progress".to_owned()),
        Some(v) => {
            let k = v.as_str().ok_or_else(Error::invalid)?;
            if !valid_note_kind(k) {
                return Err(Error::invalid());
            }
            k.to_owned()
        }
    };

    let status = match params.get("status") {
        None => existing.as_ref().and_then(|e| e.status.clone()),
        Some(Value::Null) => None,
        Some(v) => {
            let st = v.as_str().ok_or_else(Error::invalid)?.trim();
            if st.is_empty() {
                None
            } else if valid_note_status(st) {
                Some(st.to_owned())
            } else {
                return Err(Error::invalid());
            }
        }
    };

    let raw_task_key = params
        .get("task_key")
        .or_else(|| if accept_tool_aliases { params.get("task_id") } else { None });
    let task_key = match raw_task_key {
        None => existing.as_ref().and_then(|e| e.task_key.clone()),
        Some(Value::Null) => None,
        Some(v) => {
            let tk = v.as_str().ok_or_else(Error::invalid)?;
            if tk.trim().is_empty() {
                None
            } else if tk.len() <= 256 {
                Some(tk.to_owned())
            } else {
                return Err(Error::invalid());
            }
        }
    };

    let evidence_seq = match params.get("evidence_seq") {
        None => existing.as_ref().and_then(|e| e.evidence_seq),
        Some(v) => parse_optional_u64_or_str(v)?,
    };

    let raw_pinned = params
        .get("is_pinned")
        .or_else(|| if accept_tool_aliases { params.get("pinned") } else { None });
    let is_pinned = match raw_pinned {
        None | Some(Value::Null) => existing.as_ref().map(|e| e.is_pinned).unwrap_or(false),
        Some(v) => v.as_bool().ok_or_else(Error::invalid)?,
    };

    Ok(LedgerNoteEntry {
        id: note_id,
        kind,
        task_key,
        status,
        content,
        evidence_seq,
        is_pinned,
    })
}

fn daemon_status_to_json(
    status: &DaemonStatus,
    workspace_id: &str,
    session_id: Option<&str>,
) -> Value {
    let mut obj = json!({
        "daemon_id": status.daemon_id.as_str(),
        "workspace_id": workspace_id,
        "cmd": status.cmd,
        "state": status.state,
        "started_at_ms": status.started_at_ms,
    });
    if let Some(sid) = session_id {
        obj["session_id"] = json!(sid);
    }
    if let Some(pid) = status.pid {
        obj["pid"] = json!(pid);
    }
    if let Some(port) = status.port {
        obj["port"] = json!(port);
    }
    if let Some(code) = status.exit_code {
        obj["exit_code"] = json!(code);
    }
    obj
}

fn live_job_to_json(record: &JobRecord, session_id: &str) -> Value {
    let mut obj = json!({
        "job_id": record.job_id.as_str(),
        "kind": record.kind.as_str(),
        "state": record.state.as_str(),
        "session_id": session_id,
        "command": record.command,
        "created_at_ms": record.created_at_ms,
        "updated_at_ms": record.updated_at_ms,
    });
    if let Some(code) = record.exit_code {
        obj["exit_code"] = json!(code);
    }
    obj
}

fn is_finished_job_state(state: &str) -> bool {
    matches!(
        state,
        "succeeded" | "failed" | "cancelled" | "timed_out" | "uncertain"
    )
}

fn db_job_to_json(
    id: String,
    session_id: Option<String>,
    call_id: Option<String>,
    kind: String,
    state: String,
    spec_json: String,
    result_json: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
) -> Value {
    let spec: Value = serde_json::from_str(&spec_json).unwrap_or(Value::Null);
    let result: Value = result_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let mut obj = json!({
        "job_id": id,
        "kind": kind,
        "state": state,
        "created_at_ms": created_at_ms,
        "updated_at_ms": updated_at_ms,
    });
    if let Some(sid) = session_id {
        obj["session_id"] = json!(sid);
    }
    if let Some(cid) = call_id {
        obj["call_id"] = json!(cid);
    }
    if let Some(cmd) = spec
        .get("command")
        .or_else(|| spec.get("cmd"))
        .or_else(|| spec.get("command_summary"))
        .and_then(Value::as_str)
    {
        obj["command"] = json!(cmd);
    }
    if let Some(summary) = result
        .get("summary")
        .or_else(|| result.get("output_summary"))
        .or_else(|| spec.get("summary"))
        .and_then(Value::as_str)
    {
        obj["summary"] = json!(summary);
    }
    if let Some(code) = result.get("exit_code").and_then(Value::as_i64) {
        obj["exit_code"] = json!(code);
    }
    if let Some(cp) = result
        .get("checkpoint_id")
        .or_else(|| spec.get("checkpoint_id"))
        .and_then(Value::as_str)
    {
        obj["checkpoint_id"] = json!(cp);
    }
    if let Some(tail) = result
        .get("output_tail")
        .or_else(|| result.get("output"))
        .and_then(Value::as_str)
    {
        obj["output_tail"] = json!(tail);
    }
    obj
}

/// Shared read-only ledger projection used by both `ledger.get` RPC and `h.ledger({ action: "get" })`.
pub(super) fn ledger_get_from_store(store: &Store, sid: &str, params: &Value) -> Result<Value> {
    if !valid_id(sid) || sid == "global" {
        return Err(Error::invalid());
    }
    let kind_filter = params
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    if let Some(ref k) = kind_filter {
        if !valid_note_kind(k) {
            return Err(Error::invalid());
        }
    }
    let task_filter = params
        .get("task_key")
        .or_else(|| params.get("task_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let pinned_only = params
        .get("pinned_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(200)
        .clamp(1, 500) as i64;
    let sid_owned = sid.to_owned();
    store.read_with(move |c| {
        let exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state<>'deleted')",
            [&sid_owned],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(harness_store::StoreError::NotFound {
                entity: "session",
                id: sid_owned,
            });
        }
        let mut q = c.prepare(
            "SELECT id, kind, task_key, status, content, evidence_seq, is_pinned, created_at_ms, updated_at_ms
             FROM ledger_note
             WHERE session_id = ?1
               AND (?2 IS NULL OR kind = ?2)
               AND (?3 IS NULL OR task_key = ?3)
               AND (?4 = 0 OR is_pinned = 1)
             ORDER BY is_pinned DESC, updated_at_ms DESC, id DESC
             LIMIT ?5",
        )?;
        let rows = q.query_map(
            (
                &sid_owned,
                kind_filter.as_deref(),
                task_filter.as_deref(),
                i64::from(pinned_only),
                limit,
            ),
            |r| {
                let mut item = json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "content": r.get::<_, String>(4)?,
                    "is_pinned": r.get::<_, i64>(6)? != 0,
                    "created_at_ms": r.get::<_, i64>(7)?,
                    "updated_at_ms": r.get::<_, i64>(8)?,
                });
                if let Some(tk) = r.get::<_, Option<String>>(2)? {
                    item["task_key"] = json!(tk);
                }
                if let Some(st) = r.get::<_, Option<String>>(3)? {
                    item["status"] = json!(st);
                }
                if let Some(ev) = r.get::<_, Option<i64>>(5)? {
                    item["evidence_seq"] = json!(ev);
                }
                Ok(item)
            },
        )?;
        let notes: Vec<Value> = rows.collect::<std::result::Result<Vec<_>, _>>()?;

        let mut msg_q = c.prepare(
            "SELECT id FROM message WHERE session_id=?1 AND is_pinned=1 ORDER BY finalized_seq ASC",
        )?;
        let pinned_messages: Vec<String> = msg_q
            .query_map([&sid_owned], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut file_q = c.prepare(
            "SELECT path_display FROM file_workset WHERE session_id=?1 AND is_pinned=1 ORDER BY last_touched_seq DESC",
        )?;
        let pinned_files: Vec<String> = file_q
            .query_map([&sid_owned], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut note_q = c.prepare(
            "SELECT id FROM ledger_note WHERE session_id=?1 AND is_pinned=1 ORDER BY updated_at_ms DESC",
        )?;
        let pinned_notes: Vec<String> = note_q
            .query_map([&sid_owned], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(json!({
            "session_id": sid_owned,
            "notes": notes,
            "pins": {
                "messages": pinned_messages,
                "files": pinned_files,
                "notes": pinned_notes,
            }
        }))
    })
    .map_err(Error::from)
}

/// Shared run_code `h.history` handler: safe transcript search or bounded seq read within `session_id`.
pub(super) fn history_tool_from_store(
    store: &Store,
    session_id: &str,
    args: &Value,
) -> std::result::Result<Value, ToolsError> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_else(|| if args.get("seq").is_some() { "read" } else { "search" });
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
            let before_seq = args
                .get("before_seq")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 50) as usize;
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
            let offset = args
                .get("offset_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(4096)
                .clamp(4, 32 * 1024) as usize;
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
                return Err(ToolsError::InvalidArgument(format!(
                    "history seq {seq} not found in session"
                )));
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

/// Shared run_code `h.ledger` handler (read + write within the current session).
pub(super) fn ledger_tool_from_store(
    store: &Store,
    dispatcher: &Dispatcher,
    session_id: &str,
    args: &Value,
    readonly: bool,
) -> std::result::Result<Value, ToolsError> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("get");
    match action {
        "get" | "read" | "list" => ledger_get_from_store(store, session_id, args)
            .map_err(|e| ToolsError::InvalidArgument(format!("h.ledger get failed: {}", e.message))),
        "upsert" | "append" => {
            if readonly {
                return Err(ToolsError::PermissionDenied(
                    "PERMISSION_DENIED: mutating h.ledger is not available in a readonly session".into(),
                ));
            }
            let note = build_ledger_upsert_note(store, session_id, args, true).map_err(|e| {
                ToolsError::InvalidArgument(format!("h.ledger upsert invalid arguments: {}", e.message))
            })?;
            let events = harness_runtime::execute_store_record_note(
                store,
                &SessionId::new(session_id),
                &note,
            )
            .map_err(|e| ToolsError::InvalidArgument(format!("h.ledger upsert failed: {e}")))?;
            let seq = events.last().map(|(s, _)| *s).unwrap_or(0);
            let _ = dispatcher.commit(|_| Ok(()));
            let now = auth::now_ms();
            Ok(json!({
                "session_id": session_id,
                "note": {
                    "id": note.id,
                    "kind": note.kind,
                    "task_key": note.task_key,
                    "status": note.status,
                    "content": note.content,
                    "evidence_seq": note.evidence_seq,
                    "is_pinned": note.is_pinned,
                    "updated_at_ms": now,
                },
                "seq": seq.to_string(),
            }))
        }
        "delete" => {
            if readonly {
                return Err(ToolsError::PermissionDenied(
                    "PERMISSION_DENIED: mutating h.ledger is not available in a readonly session".into(),
                ));
            }
            let note_id = args
                .get("note_id")
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| ToolsError::InvalidArgument("h.ledger delete requires 'note_id'".into()))?
                .to_owned();
            let sid = session_id.to_owned();
            let now = auth::now_ms();
            let (deleted, seq) = dispatcher
                .commit(move |st| {
                    st.write_with(move |tx, _| {
                        let existing: Option<(String, Option<String>, String)> = tx
                            .query_row(
                                "SELECT kind, task_key, content FROM ledger_note WHERE session_id=?1 AND id=?2",
                                (&sid, &note_id),
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .ok();
                        let Some((kind, task_key, content)) = existing else {
                            let cur: u64 = tx.query_row(
                                "SELECT last_seq FROM stream WHERE id=?1",
                                [&sid],
                                |r| r.get(0),
                            )?;
                            return Ok((false, cur));
                        };
                        tx.execute(
                            "DELETE FROM ledger_note WHERE session_id=?1 AND id=?2",
                            (&sid, &note_id),
                        )?;
                        let next_seq: i64 = tx.query_row(
                            "SELECT last_seq + 1 FROM stream WHERE id=?1",
                            [&sid],
                            |r| r.get(0),
                        )?;
                        tx.execute(
                            "UPDATE stream SET last_seq=?1 WHERE id=?2",
                            (next_seq, &sid),
                        )?;
                        let evt_id = format!("evt_note_del_{}_{}", next_seq, now);
                        let payload = json!({
                            "note_id": note_id,
                            "session_id": sid,
                            "kind": kind,
                            "task_key": task_key,
                            "status": "revoked",
                            "content": content,
                            "is_pinned": false,
                            "source": "user_rpc",
                        })
                        .to_string();
                        tx.execute(
                            "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                             VALUES (?1, ?2, ?3, 'note.recorded', 1, ?4, ?5)",
                            (&evt_id, &sid, next_seq, now, &payload),
                        )?;
                        Ok((true, next_seq as u64))
                    })
                    .map_err(Error::from)
                })
                .map_err(|e| ToolsError::InvalidArgument(format!("h.ledger delete failed: {}", e.message)))?;
            Ok(json!({
                "session_id": session_id,
                "deleted": deleted,
                "seq": seq.to_string(),
            }))
        }
        "pin" => {
            if readonly {
                return Err(ToolsError::PermissionDenied(
                    "PERMISSION_DENIED: mutating h.ledger is not available in a readonly session".into(),
                ));
            }
            let note_id = args
                .get("note_id")
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| ToolsError::InvalidArgument("h.ledger pin requires 'note_id'".into()))?
                .to_owned();
            let pinned = args
                .get("is_pinned")
                .or_else(|| args.get("pinned"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let sid = session_id.to_owned();
            let now = auth::now_ms();
            let seq = dispatcher
                .commit(move |st| {
                    st.write_with(move |tx, _| {
                        let changed = tx.execute(
                            "UPDATE ledger_note SET is_pinned=?1, updated_at_ms=?2 WHERE session_id=?3 AND id=?4",
                            (i64::from(pinned), now, &sid, &note_id),
                        )?;
                        if changed == 0 {
                            return Err(harness_store::StoreError::NotFound {
                                entity: "ledger_note",
                                id: note_id,
                            });
                        }
                        let next_seq: i64 = tx.query_row(
                            "SELECT last_seq + 1 FROM stream WHERE id=?1",
                            [&sid],
                            |r| r.get(0),
                        )?;
                        tx.execute(
                            "UPDATE stream SET last_seq=?1 WHERE id=?2",
                            (next_seq, &sid),
                        )?;
                        let evt_id = format!("evt_pin_{}_{}", next_seq, now);
                        let payload = json!({
                            "session_id": sid,
                            "target_kind": "note",
                            "target_id": note_id,
                            "pinned": pinned,
                        })
                        .to_string();
                        tx.execute(
                            "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                             VALUES (?1, ?2, ?3, 'pin.changed', 1, ?4, ?5)",
                            (&evt_id, &sid, next_seq, now, &payload),
                        )?;
                        Ok(next_seq as u64)
                    })
                    .map_err(Error::from)
                })
                .map_err(|e| ToolsError::InvalidArgument(format!("h.ledger pin failed: {}", e.message)))?;
            Ok(json!({
                "session_id": session_id,
                "pinned": pinned,
                "seq": seq.to_string(),
            }))
        }
        other => Err(ToolsError::InvalidArgument(format!(
            "unsupported h.ledger action '{other}'; expected get|upsert|delete|pin"
        ))),
    }
}

impl RuntimeService {
    /// `pin.toggle` — toggle permanent pin on a message, file slice, or ledger note.
    pub async fn pin_toggle(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "pin.toggle", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let req: PinToggleRequest = serde_json::from_value(params).map_err(|_| Error::invalid())?;
        if !valid_id(&req.session_id) || req.session_id == "global" || !valid_id(&req.target_id) {
            return Err(Error::invalid());
        }
        let expected_seq = req
            .expected_seq
            .as_deref()
            .map(decimal)
            .transpose()?;

        let _gate = self.lock_session_gate_undrained(&req.session_id).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        if let Some(expected) = expected_seq {
            let sid = req.session_id.clone();
            let current: u64 = self.store.read_with(move |c| {
                Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1", [&sid], |r| r.get(0))?)
            })?;
            if current != expected {
                return Err(Error::rpc(-32005, "REVISION_CONFLICT"));
            }
        }
        let handle = self.ensure_session(&req.session_id)?;
        let outcome = handle
            .toggle_pin(req.target_kind, req.target_id.clone(), req.pinned)
            .await
            .map_err(runtime_rpc_error)?;

        let acceptance = json!({
            "session_id": outcome.session_id.as_str(),
            "target_kind": outcome.target_kind,
            "target_id": outcome.target_id,
            "pinned": outcome.pinned,
            "changed": outcome.changed,
            "seq": outcome.seq.to_string(),
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    let gseq: u64 = tx.query_row(
                        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                        [],
                        |r| r.get(0),
                    )?;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })
    }

    /// `job.list` — list live and persisted background jobs (optionally filtered by session).
    pub fn job_list(&self, params: Value) -> Result<Value> {
        let session_filter = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let include_finished = params
            .get("include_finished")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;

        let mut by_id: HashMap<String, Value> = HashMap::new();
        let sf = session_filter.clone();
        let db_rows = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, session_id, call_id, kind, state, spec_json, result_json, created_at_ms, updated_at_ms
                 FROM job
                 WHERE (?1 IS NULL OR session_id = ?1)
                 ORDER BY updated_at_ms DESC
                 LIMIT ?2",
            )?;
            let rows = q.query_map((sf.as_deref(), limit as i64), |r| {
                Ok(db_job_to_json(
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        for job in db_rows {
            if let Some(id) = job["job_id"].as_str() {
                by_id.insert(id.to_owned(), job);
            }
        }

        // Overlay live in-memory job states from active session registries.
        let runners: Vec<(String, harness_tools::JobRegistry)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, _)| session_filter.as_deref().is_none_or(|f| f == sid.as_str()))
                .map(|(sid, st)| (sid.clone(), st.session_tool_runner.jobs.clone()))
                .collect()
        };
        for (sid, registry) in runners {
            for rec in registry.list() {
                let id = rec.job_id.as_str().to_owned();
                let mut val = live_job_to_json(&rec, &sid);
                if let Some(existing) = by_id.get(&id) {
                    for extra in ["call_id", "summary", "checkpoint_id"] {
                        if val.get(extra).is_none() {
                            if let Some(v) = existing.get(extra) {
                                val[extra] = v.clone();
                            }
                        }
                    }
                }
                by_id.insert(id, val);
            }
        }

        let mut jobs: Vec<Value> = by_id
            .into_values()
            .filter(|j| {
                include_finished
                    || !j["state"]
                        .as_str()
                        .is_some_and(is_finished_job_state)
            })
            .collect();
        jobs.sort_by(|a, b| {
            let bt = b["updated_at_ms"].as_i64().unwrap_or(0);
            let at = a["updated_at_ms"].as_i64().unwrap_or(0);
            bt.cmp(&at)
                .then_with(|| a["job_id"].as_str().cmp(&b["job_id"].as_str()))
        });
        jobs.truncate(limit);
        Ok(json!({ "jobs": jobs }))
    }

    /// `job.get` — fetch details for one job by id.
    pub fn job_get(&self, params: Value) -> Result<Value> {
        let job_id = params
            .get("job_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
            .ok_or_else(Error::invalid)?
            .to_owned();
        let session_filter = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);

        let jid_db = job_id.clone();
        let sf = session_filter.clone();
        let db_job = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, session_id, call_id, kind, state, spec_json, result_json, created_at_ms, updated_at_ms
                 FROM job WHERE id = ?1 AND (?2 IS NULL OR session_id = ?2)",
            )?;
            let mut rows = q.query((&jid_db, sf.as_deref()))?;
            Ok(if let Some(r) = rows.next()? {
                Some(db_job_to_json(
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            } else {
                None
            })
        })?;

        let runners: Vec<(String, harness_tools::JobRegistry)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, _)| session_filter.as_deref().is_none_or(|f| f == sid.as_str()))
                .map(|(sid, st)| (sid.clone(), st.session_tool_runner.jobs.clone()))
                .collect()
        };
        let mut found = db_job;
        let target_id = JobId::new(&job_id);
        for (sid, registry) in runners {
            if let Some(rec) = registry.get(&target_id) {
                let mut live = live_job_to_json(&rec, &sid);
                if let Some(existing) = found {
                    for extra in ["call_id", "summary", "checkpoint_id", "output_tail"] {
                        if live.get(extra).is_none() {
                            if let Some(v) = existing.get(extra) {
                                live[extra] = v.clone();
                            }
                        }
                    }
                }
                found = Some(live);
                break;
            }
        }
        let job = found.ok_or_else(Error::not_found)?;
        Ok(json!({ "job": job }))
    }

    /// `job.cancel` — cancel a running or queued background job.
    pub fn job_cancel(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = if params.get("command").is_some() {
            let c = parse_idempotent_command(device, "job.cancel", &params)?;
            if let Some(replayed) = lookup_dedupe(&self.store, &c)? {
                return Ok(replayed);
            }
            Some(c)
        } else {
            None
        };
        let job_id = params
            .get("job_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
            .ok_or_else(Error::invalid)?
            .to_owned();
        let session_filter = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);

        let runners: Vec<harness_tools::JobRegistry> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, _)| session_filter.as_deref().is_none_or(|f| f == sid.as_str()))
                .map(|(_, st)| st.session_tool_runner.jobs.clone())
                .collect()
        };
        // 还在运行的作业只发停止请求，状态、输出和完成通知由它自己的结算写库；抢先改库会让结算落空。
        // A running job is only asked to stop: its own settlement stores the state, output and notice,
        // and finds nothing to settle if this call has already rewritten the row.
        let target_id = JobId::new(&job_id);
        let registry = runners.iter().find(|registry| registry.get(&target_id).is_some());
        let mut live = registry.filter(|registry| !registry.is_settled(&target_id)).map(|registry| registry.cancel(&target_id));
        let mut live_state = registry.and_then(|registry| registry.get(&target_id)).map(|r| r.state.as_str().to_owned());
        if registry.is_none() {
            let (jid, sf) = (job_id.clone(), session_filter.clone());
            let child: Option<(String, String)> = self.store.read_with(move |c| {
                let mut q = c.prepare("SELECT session_id, json_extract(spec_json,'$.child_id') FROM job
                    WHERE id=?1 AND kind='subagent' AND state='running' AND json_extract(spec_json,'$.child_id') IS NOT NULL
                      AND (?2 IS NULL OR session_id=?2)")?;
                let mut rows = q.query((&jid, sf.as_deref()))?;
                Ok(match rows.next()? { Some(r) => Some((r.get(0)?, r.get(1)?)), None => None })
            })?;
            if let Some((parent, child)) = child {
                let reply = self.session_stop_subagent(json!({ "session_id": parent, "subagent_id": child }))?;
                if reply["status"] == "requested" {
                    (live, live_state) = (Some(true), Some("running".to_owned()));
                }
            }
        }
        if let Some(cancelled) = live {
            return self.finish_job_cancel(cmd, job_id, cancelled, live_state);
        }

        let jid_db = job_id.clone();
        let sf = session_filter.clone();
        let now = auth::now_ms();
        let (db_found, db_cancelled, db_state) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    let row: Option<(Option<String>, String)> = tx
                        .query_row(
                            "SELECT session_id, state FROM job WHERE id=?1 AND (?2 IS NULL OR session_id=?2)",
                            (&jid_db, sf.as_deref()),
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    let Some((sid, state)) = row else {
                        return Ok((false, false, None));
                    };
                    if matches!(state.as_str(), "queued" | "running") {
                        tx.execute(
                            "UPDATE job SET state='cancelled', updated_at_ms=?2 WHERE id=?1",
                            (&jid_db, now),
                        )?;
                        if let Some(sid) = sid {
                            if let Ok(next_seq) = tx.query_row(
                                "SELECT last_seq + 1 FROM stream WHERE id=?1",
                                [&sid],
                                |r| r.get::<_, i64>(0),
                            ) {
                                tx.execute(
                                    "UPDATE stream SET last_seq=?1 WHERE id=?2",
                                    (next_seq, &sid),
                                )?;
                                let evt_id = format!("evt_job_cancel_{}_{}", next_seq, now);
                                let payload = json!({
                                    "job_id": jid_db,
                                    "state": "cancelled",
                                })
                                .to_string();
                                tx.execute(
                                    "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                                     VALUES (?1, ?2, ?3, 'job.changed', 1, ?4, ?5)",
                                    (&evt_id, &sid, next_seq, now, &payload),
                                )?;
                            }
                        }
                        Ok((true, true, Some("cancelled".to_owned())))
                    } else {
                        Ok((true, false, Some(state)))
                    }
                })
                .map_err(Error::from)
        })?;

        if !db_found && live_state.is_none() {
            return Err(Error::not_found());
        }
        self.finish_job_cancel(cmd, job_id, db_cancelled, db_state.or(live_state))
    }

    fn finish_job_cancel(&self, cmd: Option<IdempotentCommand>, job_id: String, cancelled: bool, state: Option<String>) -> Result<Value> {
        let state = state.unwrap_or_else(|| if cancelled { "cancelled".into() } else { "unknown".into() });
        let acceptance = json!({
            "job_id": job_id,
            "cancelled": cancelled,
            "state": state,
        });
        if let Some(cmd) = cmd {
            let acceptance_str = serde_json::to_string(&acceptance)?;
            return Ok(self.store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx!(tx, &cmd)? {
                    return Ok(prev);
                }
                let gseq: u64 = tx.query_row(
                    "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                    [],
                    |r| r.get(0),
                )?;
                insert_dedupe_in_tx!(tx, &cmd, gseq, &acceptance_str)?;
                Ok(acceptance)
            })?);
        }
        Ok(acceptance)
    }

    /// `daemon.list` — list managed daemons across active sessions (optionally filtered by session/workspace).
    pub fn daemon_list(&self, params: Value) -> Result<Value> {
        let session_filter = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let workspace_filter = params
            .get("workspace_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);

        let targets: Vec<(String, String, Arc<Mutex<ToolGateway>>)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, st)| {
                    session_filter.as_deref().is_none_or(|f| f == sid.as_str())
                        && workspace_filter
                            .as_deref()
                            .is_none_or(|w| w == st.workspace_id.as_str())
                })
                .map(|(sid, st)| {
                    (
                        sid.clone(),
                        st.workspace_id.clone(),
                        Arc::clone(&st.session_tool_runner.gateway),
                    )
                })
                .collect()
        };

        let mut seen = HashSet::new();
        let mut daemons = Vec::new();
        for (sid, ws_id, gateway) in targets {
            let list = gateway.lock().expect("gateway").daemons().list();
            for st in list {
                let key = (ws_id.clone(), st.daemon_id.as_str().to_owned());
                if seen.insert(key) {
                    daemons.push(daemon_status_to_json(&st, &ws_id, Some(&sid)));
                }
            }
        }
        daemons.sort_by(|a, b| {
            b["started_at_ms"]
                .as_i64()
                .cmp(&a["started_at_ms"].as_i64())
                .then_with(|| a["daemon_id"].as_str().cmp(&b["daemon_id"].as_str()))
        });
        Ok(json!({ "daemons": daemons }))
    }

    /// `daemon.control` — start, stop, restart, or read logs of a managed workspace daemon.
    pub fn daemon_control(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = if params.get("command").is_some() {
            let c = parse_idempotent_command(device, "daemon.control", &params)?;
            if let Some(replayed) = lookup_dedupe(&self.store, &c)? {
                return Ok(replayed);
            }
            Some(c)
        } else {
            None
        };
        let daemon_id = params
            .get("daemon_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
            .ok_or_else(Error::invalid)?
            .to_owned();
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        if !matches!(action.as_str(), "start" | "stop" | "restart" | "logs") {
            return Err(Error::invalid());
        }
        let session_filter = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let workspace_filter = params
            .get("workspace_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);

        if let Some(ref sid) = session_filter {
            let _ = self.ensure_session(sid)?;
        }

        let target: Option<(String, String, Arc<Mutex<ToolGateway>>)> = {
            let map = self.sessions.lock().expect("sessions");
            if let Some(ref sid) = session_filter {
                map.get(sid).map(|st| {
                    (
                        sid.clone(),
                        st.workspace_id.clone(),
                        Arc::clone(&st.session_tool_runner.gateway),
                    )
                })
            } else {
                // First look for an active session already owning this daemon_id.
                let mut owning = None;
                let mut ws_fallback = None;
                for (sid, st) in map.iter() {
                    if workspace_filter
                        .as_deref()
                        .is_some_and(|w| w != st.workspace_id.as_str())
                    {
                        continue;
                    }
                    if ws_fallback.is_none() {
                        ws_fallback = Some((
                            sid.clone(),
                            st.workspace_id.clone(),
                            Arc::clone(&st.session_tool_runner.gateway),
                        ));
                    }
                    let has = st
                        .session_tool_runner
                        .gateway
                        .lock()
                        .expect("gateway")
                        .daemons()
                        .status(&daemon_id)
                        .is_ok();
                    if has {
                        owning = Some((
                            sid.clone(),
                            st.workspace_id.clone(),
                            Arc::clone(&st.session_tool_runner.gateway),
                        ));
                        break;
                    }
                }
                owning.or(ws_fallback)
            }
        };
        let (sid, ws_id, gateway) = target.ok_or_else(Error::not_found)?;

        let map_tools_err = |e: ToolsError| match e {
            ToolsError::DaemonNotFound { .. } => Error::not_found(),
            ToolsError::DaemonAlreadyRunning { .. } => Error::rpc(-32009, "DAEMON_ALREADY_RUNNING"),
            ToolsError::InvalidArgument(_) => Error::invalid(),
            ToolsError::PermissionDenied(_) => Error::forbidden(),
            _ => Error::internal(),
        };

        let result = match action.as_str() {
            "logs" => {
                let tail_lines = params
                    .get("tail_lines")
                    .or_else(|| params.get("lines"))
                    .and_then(Value::as_u64)
                    .map(|n| n.clamp(1, 2000) as usize);
                let logs = gateway
                    .lock()
                    .expect("gateway")
                    .daemons()
                    .logs(&daemon_id, DaemonLogsOptions { lines: tail_lines })
                    .map_err(map_tools_err)?;
                let lines: Vec<String> = logs.lines.into_iter().map(|l| l.text).collect();
                json!({
                    "daemon_id": logs.daemon_id.as_str(),
                    "lines": lines,
                    "truncated": logs.truncated,
                })
            }
            "start" => {
                let cmd_str = params
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(Error::invalid)?;
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let status = gateway
                    .lock()
                    .expect("gateway")
                    .daemons()
                    .start(
                        &daemon_id,
                        cmd_str,
                        DaemonStartOptions {
                            cwd,
                            ..Default::default()
                        },
                    )
                    .map_err(map_tools_err)?;
                json!({
                    "daemon": daemon_status_to_json(&status, &ws_id, Some(&sid)),
                    "ok": true,
                })
            }
            "stop" => {
                let status = gateway
                    .lock()
                    .expect("gateway")
                    .daemons()
                    .stop(&daemon_id)
                    .map_err(map_tools_err)?;
                json!({
                    "daemon": daemon_status_to_json(&status, &ws_id, Some(&sid)),
                    "ok": true,
                })
            }
            "restart" => {
                let gw = gateway.lock().expect("gateway");
                let existing = gw.daemons().status(&daemon_id).ok();
                let cmd_str = params
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| existing.as_ref().map(|s| s.cmd.clone()))
                    .ok_or_else(Error::invalid)?;
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if existing.is_some() {
                    let _ = gw.daemons().stop(&daemon_id);
                }
                let status = gw
                    .daemons()
                    .start(
                        &daemon_id,
                        &cmd_str,
                        DaemonStartOptions {
                            cwd,
                            ..Default::default()
                        },
                    )
                    .map_err(map_tools_err)?;
                json!({
                    "daemon": daemon_status_to_json(&status, &ws_id, Some(&sid)),
                    "ok": true,
                })
            }
            _ => unreachable!(),
        };

        if let Some(cmd) = cmd {
            let result_str = serde_json::to_string(&result)?;
            return Ok(self.store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx!(tx, &cmd)? {
                    return Ok(prev);
                }
                let gseq: u64 = tx.query_row(
                    "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                    [],
                    |r| r.get(0),
                )?;
                insert_dedupe_in_tx!(tx, &cmd, gseq, &result_str)?;
                Ok(result)
            })?);
        }
        Ok(result)
    }

    /// `ledger.get` — read session ledger notes and pinned items.
    pub fn ledger_get(&self, params: Value) -> Result<Value> {
        let sid = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        ledger_get_from_store(&self.store, sid, &params)
    }

    /// `ledger.update` — upsert, delete, or pin a ledger note with atomic dedupe & actor tower update.
    pub async fn ledger_update(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "ledger.update", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let sid = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s) && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("upsert")
            .to_owned();
        if !matches!(action.as_str(), "upsert" | "delete" | "pin") {
            return Err(Error::invalid());
        }

        let _gate = self.lock_session_gate_undrained(&sid).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }

        let acceptance = match action.as_str() {
            "pin" => {
                let note_id = params
                    .get("note_id")
                    .and_then(Value::as_str)
                    .filter(|s| valid_id(s))
                    .ok_or_else(Error::invalid)?
                    .to_owned();
                let is_pinned = params
                    .get("is_pinned")
                    .and_then(Value::as_bool)
                    .ok_or_else(Error::invalid)?;
                let handle = self.ensure_session(&sid)?;
                let outcome = handle
                    .toggle_pin(PinTargetKind::Note, note_id.clone(), is_pinned)
                    .await
                    .map_err(runtime_rpc_error)?;
                json!({
                    "session_id": sid,
                    "seq": outcome.seq.to_string(),
                    "note": {
                        "id": note_id,
                        "is_pinned": is_pinned,
                    }
                })
            }
            "delete" => {
                let note_id = params
                    .get("note_id")
                    .and_then(Value::as_str)
                    .filter(|s| valid_id(s))
                    .ok_or_else(Error::invalid)?
                    .to_owned();
                let sid_tx = sid.clone();
                let nid_tx = note_id.clone();
                let now = auth::now_ms();
                let (deleted, seq) = self.dispatcher.commit(move |store| {
                    store
                        .write_with(move |tx, _| {
                            let existing: Option<(String, Option<String>, String)> = tx
                                .query_row(
                                    "SELECT kind, task_key, content FROM ledger_note WHERE session_id=?1 AND id=?2",
                                    (&sid_tx, &nid_tx),
                                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                                )
                                .ok();
                            let Some((kind, task_key, content)) = existing else {
                                let cur: u64 = tx.query_row(
                                    "SELECT last_seq FROM stream WHERE id=?1",
                                    [&sid_tx],
                                    |r| r.get(0),
                                )?;
                                return Ok((false, cur));
                            };
                            tx.execute(
                                "DELETE FROM ledger_note WHERE session_id=?1 AND id=?2",
                                (&sid_tx, &nid_tx),
                            )?;
                            let next_seq: i64 = tx.query_row(
                                "SELECT last_seq + 1 FROM stream WHERE id=?1",
                                [&sid_tx],
                                |r| r.get(0),
                            )?;
                            tx.execute(
                                "UPDATE stream SET last_seq=?1 WHERE id=?2",
                                (next_seq, &sid_tx),
                            )?;
                            let evt_id = format!("evt_note_del_{}_{}", next_seq, now);
                            let payload = json!({
                                "note_id": nid_tx,
                                "session_id": sid_tx,
                                "kind": kind,
                                "task_key": task_key,
                                "status": "revoked",
                                "content": content,
                                "is_pinned": false,
                                "source": "user_rpc",
                            })
                            .to_string();
                            tx.execute(
                                "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                                 VALUES (?1, ?2, ?3, 'note.recorded', 1, ?4, ?5)",
                                (&evt_id, &sid_tx, next_seq, now, &payload),
                            )?;
                            Ok((true, next_seq as u64))
                        })
                        .map_err(Error::from)
                })?;
                json!({
                    "session_id": sid,
                    "deleted": deleted,
                    "seq": seq.to_string(),
                })
            }
            "upsert" => {
                let note = build_ledger_upsert_note(&self.store, &sid, &params, false)?;
                let saved_id = note.id.clone();
                let kind = note.kind.clone();
                let task_key = note.task_key.clone();
                let status = note.status.clone();
                let content = note.content.clone();
                let evidence_seq = note.evidence_seq;
                let is_pinned = note.is_pinned;
                let handle = self.ensure_session(&sid)?;
                handle.record_note(note).await.map_err(runtime_rpc_error)?;
                let sid_seq = sid.clone();
                let nid_q = saved_id.clone();
                let (seq, created_at_ms, updated_at_ms) = self.store.read_with(move |c| {
                    let seq: u64 = c.query_row(
                        "SELECT last_seq FROM stream WHERE id=?1",
                        [&sid_seq],
                        |r| r.get(0),
                    )?;
                    let (cr, up): (i64, i64) = c
                        .query_row(
                            "SELECT created_at_ms, updated_at_ms FROM ledger_note WHERE session_id=?1 AND id=?2",
                            (&sid_seq, &nid_q),
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap_or_else(|_| {
                            let n = auth::now_ms();
                            (n, n)
                        });
                    Ok((seq, cr, up))
                })?;
                let mut note_obj = json!({
                    "id": saved_id,
                    "kind": kind,
                    "content": content,
                    "is_pinned": is_pinned,
                    "created_at_ms": created_at_ms,
                    "updated_at_ms": updated_at_ms,
                });
                if let Some(tk) = task_key {
                    note_obj["task_key"] = json!(tk);
                }
                if let Some(st) = status {
                    note_obj["status"] = json!(st);
                }
                if let Some(ev) = evidence_seq {
                    note_obj["evidence_seq"] = json!(ev);
                }
                json!({
                    "session_id": sid,
                    "note": note_obj,
                    "seq": seq.to_string(),
                })
            }
            _ => unreachable!(),
        };

        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    let gseq: u64 = tx.query_row(
                        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                        [],
                        |r| r.get(0),
                    )?;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })
    }

    /// `session.fork` — fork a new top-level session from any checkpoint or message seq,
    /// copying context spec, active messages, ledger notes, and file workset cleanly so
    /// the new branch shares the exact KV-cache prefix with the parent up to the fork cut.
    pub async fn session_fork(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "session.fork", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let source_sid = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s) && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let from_checkpoint_id = params
            .get("from_checkpoint_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
            .map(str::to_owned);
        let from_seq_param = match params.get("from_seq") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(n.as_u64().ok_or_else(Error::invalid)?),
            Some(Value::String(s)) => Some(decimal(s)?),
            _ => return Err(Error::invalid()),
        };
        let requested_title = params
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 200)
            .map(str::to_owned);

        let _gate = self.lock_session_gate_undrained(&source_sid).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }

        // Load source session metadata and validate fork point.
        let src_q = source_sid.clone();
        let cp_q = from_checkpoint_id.clone();
        let (
            workspace_id,
            ws_display,
            orig_title,
            baseline_tier,
            active_tier,
            backend_id,
            model_id,
            current_thinking,
            override_duration,
            features_json,
            policy_json,
            settings_json,
            source_last_seq,
            checkpoint_seq,
            notes,
            workset,
            experience,
        ) = self.store.read_with(move |c| {
            let row = c
                .query_row(
                    "SELECT s.workspace_id, w.path_display, s.title, s.baseline_tier, s.active_tier,
                            s.backend_id, s.model_id, s.current_thinking, s.override_duration,
                            s.features_json, s.policy_json, s.settings_json, st.last_seq
                     FROM session s
                     JOIN workspace w ON w.id = s.workspace_id
                     JOIN stream st ON st.id = s.id
                     WHERE s.id = ?1 AND s.state <> 'deleted'",
                    [&src_q],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                            r.get::<_, String>(9)?,
                            r.get::<_, String>(10)?,
                            r.get::<_, String>(11)?,
                            r.get::<_, u64>(12)?,
                        ))
                    },
                )
                .map_err(|_| harness_store::StoreError::NotFound {
                    entity: "session",
                    id: src_q.clone(),
                })?;

            let cp_seq: Option<u64> = if let Some(ref cp_id) = cp_q {
                let s: u64 = c
                    .query_row(
                        "SELECT through_seq FROM checkpoint WHERE session_id=?1 AND id=?2",
                        (&src_q, cp_id),
                        |r| r.get(0),
                    )
                    .map_err(|_| harness_store::StoreError::NotFound {
                        entity: "checkpoint",
                        id: cp_id.clone(),
                    })?;
                Some(s)
            } else {
                None
            };

            // Bridge ledger rows are append-only revisions: carry the latest one per task at the cut.
            let cut = cp_seq.or(from_seq_param).unwrap_or(row.12);
            let mut nq = c.prepare(
                "SELECT n.id, n.kind, n.task_key, n.status, n.content, n.evidence_seq, n.is_pinned, n.created_at_ms, n.updated_at_ms
                 FROM ledger_note n JOIN event e ON e.event_id = n.source_event_id
                 WHERE n.session_id = ?1 AND (n.id NOT LIKE 'bridge-ledger-%' OR (e.seq <= ?2 AND NOT EXISTS (
                     SELECT 1 FROM ledger_note later JOIN event f ON f.event_id = later.source_event_id
                     WHERE later.session_id = n.session_id AND later.task_key = n.task_key
                       AND later.id LIKE 'bridge-ledger-%' AND f.seq > e.seq AND f.seq <= ?2)))",
            )?;
            let notes: Vec<(String, String, Option<String>, Option<String>, String, Option<i64>, i64, i64, i64)> = nq
                .query_map((&src_q, cut), |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut wq = c.prepare(
                "SELECT workspace_id, path_key, path_display, current_blob_hash, rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms
                 FROM file_workset WHERE session_id = ?1",
            )?;
            let workset: Vec<(String, String, String, String, String, i64, i64, i64, i64)> = wq
                .query_map([&src_q], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            Ok((
                row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
                row.11, row.12, cp_seq, notes, workset,
                crate::agy_mcp::window::experience::Pool::load(c, &src_q, cut as i64)?.snapshot(),
            ))
        })?;

        let target_seq = match (checkpoint_seq, from_seq_param) {
            (Some(s), _) => s,
            (None, Some(s)) => {
                if s > source_last_seq {
                    return Err(Error::invalid());
                }
                s
            }
            (None, None) => source_last_seq,
        };

        // Reconstruct exact context state up to target_seq (preserves KV-cache prefix & tower).
        let reconstructed = harness_runtime::rewind::reconstruct_session_context_up_to(
            &self.store,
            &SessionId::new(&source_sid),
            Some(target_seq),
            None,
        )
        .map_err(runtime_rpc_error)?;

        let new_sid = format!("ses_{}", auth::random_secret()?);
        let new_title = requested_title.unwrap_or_else(|| format!("{orig_title} (Fork)"));
        let now = auth::now_ms();

        let mut settings_val: Value =
            serde_json::from_str(&settings_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = settings_val.as_object_mut() {
            obj.insert(
                "forked_from".to_owned(),
                json!({
                    "session_id": source_sid,
                    "seq": target_seq.to_string(),
                    "checkpoint_id": from_checkpoint_id,
                }),
            );
            // Forked sessions are user-owned top-level branches, not scheduled automation slots.
            obj.remove("origin");
            obj.remove("automation_id");
        }
        let settings_str = serde_json::to_string(&settings_val)?;
        let features_val: Value = serde_json::from_str(&features_json).unwrap_or_else(|_| json!({}));
        let policy_val: Value = serde_json::from_str(&policy_json).unwrap_or_else(|_| json!({}));
        let policy_id = policy_val
            .get("policy_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();

        // Serialize active messages & context spec blobs outside the write transaction.
        let mut msg_blobs: Vec<(harness_types::Message, harness_types::BlobRef)> = Vec::new();
        for msg in &reconstructed.window_messages {
            let bytes = serde_json::to_vec(msg)?;
            let blob_ref = self.store.put_blob(&bytes, "application/json")?;
            msg_blobs.push((msg.clone(), blob_ref));
        }

        let state = &reconstructed.tower_state;
        let spec = harness_runtime::ContextSpecPayload {
            epoch_no: state.epoch_no,
            epoch_id: state.epoch_id.clone(),
            reason: ContextActivationReason::Initial,
            sealed_layer3_text: state.sealed_layer3_text.clone(),
            core_ledger_summary: state.core_ledger_summary.clone(),
            pinned_items: state.pinned_items.clone(),
            notes: state.notes.clone(),
            hot_files: state.hot_files.clone(),
            chapter_cards: state.chapter_cards.clone(),
            recent_skeletal_history: state.recent_skeletal_history.clone(),
            active_messages: reconstructed.window_messages.clone(),
            rewound_to_checkpoint_id: None,
            through_seq: Some(target_seq),
            file_change_cut: None,
            tx_start_checkpoint_id: None,
            last_prefix_blake3: state.last_prefix_blake3.clone(),
            last_canonical_blake3: state.last_canonical_blake3.clone(),
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
        };
        let spec_ref = self
            .store
            .put_blob(&serde_json::to_vec(&spec)?, "application/json")?;

        let created_payload = serde_json::to_string(&json!({
            "session_id": new_sid,
            "workspace_id": workspace_id,
            "workspace_path": ws_display,
            "title": new_title,
            "baseline_tier": baseline_tier,
            "active_tier": active_tier,
            "backend": backend_id,
            "model": model_id,
            "thinking": current_thinking,
            "features": features_val,
            "policy_id": policy_id,
            "forked_from_session_id": source_sid,
            "forked_from_seq": target_seq.to_string(),
        }))?;
        let created_evt_id = format!("evt_{}", auth::random_secret()?);
        let ctx_evt_id = format!("evt_{}", auth::random_secret()?);
        let listed_evt_id = format!("evt_{}", auth::random_secret()?);
        let epoch_id = reconstructed.tower_state.epoch_id.clone();

        let new_sid_tx = new_sid.clone();
        let src_sid_tx = source_sid.clone();
        let ws_id_tx = workspace_id.clone();
        let title_tx = new_title.clone();
        let cmd_clone = cmd.clone();

        let out = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    tx.execute(
                        "INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 0)",
                        [&new_sid_tx],
                    )?;
                    tx.execute(
                        "INSERT INTO session (
                            id, workspace_id, parent_session_id, title,
                            baseline_tier, active_tier, backend_id, model_id,
                            current_thinking, override_duration, consecutive_low_failures, epoch_no,
                            features_json, policy_json, settings_json, state,
                            created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, ?13, 'idle', ?14, ?14)",
                        (
                            &new_sid_tx,
                            &ws_id_tx,
                            &title_tx,
                            &baseline_tier,
                            &active_tier,
                            &backend_id,
                            &model_id,
                            &current_thinking,
                            &override_duration,
                            reconstructed.tower_state.epoch_no as i64,
                            &features_json,
                            &policy_json,
                            &settings_str,
                            now,
                        ),
                    )?;

                    // Seq 1: session.created
                    let mut seq: i64 = 1;
                    tx.execute(
                        "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                         VALUES (?1, ?2, ?3, 'session.created', 1, ?4, ?5)",
                        (&created_evt_id, &new_sid_tx, seq, now, &created_payload),
                    )?;

                    // Emit finalized messages in order so UI timeline renders the inherited conversation.
                    let fork_tag = &new_sid_tx[..new_sid_tx.len().min(12)];
                    for (idx, (msg, blob_ref)) in msg_blobs.iter().enumerate() {
                        seq += 1;
                        let ev_id = format!("evt_fork_msg_{}_{}", idx, &new_sid_tx);
                        let forked_msg_id = format!("fork_{}_{}_{}", fork_tag, idx, msg.id.as_str());
                        let role_str = match msg.role {
                            harness_types::Role::User => "user",
                            harness_types::Role::Assistant => "assistant",
                            harness_types::Role::Tool => "tool",
                            harness_types::Role::System => "system_squash",
                        };
                        // Replay decodes the full event; a missing field drops the message from the model window.
                        let payload = json!({
                            "message_id": forked_msg_id,
                            "role": msg.role,
                            "content_ref": blob_ref,
                            "extracted_notes": [],
                            "finish": if msg.complete { "stop" } else { "partial" },
                            "complete": msg.complete,
                            "is_pinned": msg.is_pinned,
                        });
                        let payload_str = serde_json::to_string(&payload)?;
                        tx.execute(
                            "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                             VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, ?5)",
                            (&ev_id, &new_sid_tx, seq, now, &payload_str),
                        )?;
                        // The branch owns images and tool artifacts too, so they outlive the parent session.
                        for block in &msg.blocks {
                            let (images, blob): (&[harness_types::ToolImage], _) = match block {
                                harness_types::Block::Image { blob, .. } => (&[], Some(blob)),
                                harness_types::Block::ToolResult { images, artifact_ref, .. } => (images, artifact_ref.as_ref()),
                                _ => continue,
                            };
                            for blob in images.iter().map(|image| &image.blob).chain(blob) {
                                harness_store::link_event_blob_in_tx(tx, &ev_id, &blob.blake3, "output")?;
                            }
                        }
                        tx.execute(
                            "INSERT INTO message (
                                id, session_id, role, finalized_seq, body_hash, skeletal_summary,
                                is_squashed, is_pinned, complete, source_event_id
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9)",
                            (
                                &forked_msg_id,
                                &new_sid_tx,
                                role_str,
                                seq,
                                blob_ref.blake3.as_str(),
                                msg.skeletal_summary.as_str(),
                                i64::from(msg.is_pinned),
                                i64::from(msg.complete),
                                &ev_id,
                            ),
                        )?;
                    }

                    // Final seq: context.activated with copied ContextSpecPayload.
                    seq += 1;
                    let ctx_payload = json!({
                        "epoch_id": epoch_id.as_str(),
                        "reason": "initial",
                        "context_spec_ref": spec_ref,
                        "previous_epoch_id": Value::Null,
                    });
                    let ctx_payload_str = serde_json::to_string(&ctx_payload)?;
                    tx.execute(
                        "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                         VALUES (?1, ?2, ?3, 'context.activated', 1, ?4, ?5)",
                        (&ctx_evt_id, &new_sid_tx, seq, now, &ctx_payload_str),
                    )?;
                    harness_store::link_event_blobs_in_tx(tx, &ctx_evt_id, &ctx_payload)?;

                    // Copy ledger notes (keeping original note content/metadata, bound to fork's context event).
                    for (idx, (nid, kind, task_key, status, content, ev_seq, is_pinned, cr, up)) in
                        notes.into_iter().enumerate()
                    {
                        if ev_seq.is_some_and(|s| s > target_seq as i64) {
                            continue;
                        }
                        // Every ledger reader recognises bridge entries by this prefix.
                        let prefix = if nid.starts_with("bridge-ledger-") { "bridge-ledger-" } else { "" };
                        let forked_note_id = format!("{prefix}fork_{fork_tag}_{idx}_{nid}");
                        tx.execute(
                            "INSERT OR IGNORE INTO ledger_note (
                                id, session_id, kind, task_key, status, content,
                                evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                            (
                                forked_note_id,
                                &new_sid_tx,
                                kind,
                                task_key,
                                status,
                                content,
                                ev_seq,
                                is_pinned,
                                &ctx_evt_id,
                                cr,
                                up,
                            ),
                        )?;
                    }

                    // Numbered experience notes live in the parent's events: start the branch from their state at the cut.
                    if let Some(notes) = &experience {
                        seq += 1;
                        tx.execute(
                            "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
                            (format!("{ctx_evt_id}_experience"), &new_sid_tx, seq, crate::agy_mcp::window::experience::EVENT, now, notes.to_string()),
                        )?;
                    }

                    // Copy file workset entries up to target_seq.
                    for (ws, pkey, pdisp, hash, rev_s, touched_seq, is_hot, is_pinned, up) in workset {
                        if touched_seq > target_seq as i64 {
                            continue;
                        }
                        tx.execute(
                            "INSERT OR IGNORE INTO file_workset (
                                workspace_id, session_id, path_key, path_display, current_blob_hash,
                                rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                            (ws, &new_sid_tx, pkey, pdisp, hash, rev_s, touched_seq, is_hot, is_pinned, up),
                        )?;
                    }

                    tx.execute(
                        "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                        (seq, &new_sid_tx),
                    )?;

                    // Mirror session.listed to global stream so connected clients see the new branch.
                    tx.execute("UPDATE stream SET last_seq = last_seq + 1 WHERE id = 'global'", [])?;
                    let global_seq: i64 = tx.query_row(
                        "SELECT last_seq FROM stream WHERE id = 'global'",
                        [],
                        |r| r.get(0),
                    )?;
                    let listed_payload = json!({
                        "session_id": new_sid_tx,
                        "title": title_tx,
                    })
                    .to_string();
                    tx.execute(
                        "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                         VALUES (?1, 'global', ?2, 'session.listed', 1, ?3, ?4)",
                        (&listed_evt_id, global_seq, now, &listed_payload),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;

                    let acceptance = json!({
                        "session_id": new_sid_tx,
                        "parent_session_id": src_sid_tx,
                        "forked_from_seq": target_seq.to_string(),
                        "title": title_tx,
                        "workspace_id": ws_id_tx,
                        "seq": seq.to_string(),
                    });
                    let acceptance_str = serde_json::to_string(&acceptance)?;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::w11_review_tests::{command as cmd, Fixture};
    use super::*;

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wired_ledger_pin_fork_history_and_host_ops() {
        let f = Fixture::new();
        let sid = f.create();

        // Send one turn so we have messages and events to pin, search, and fork.
        f.service
            .turn_send(
                &f.admin,
                cmd(
                    "wb-turn-1",
                    json!({
                        "session_id": sid,
                        "skip_prefetch": true,
                        "content": [{ "type": "text", "text": "alpha-unique-needle for workbench test" }]
                    }),
                ),
            )
            .await
            .unwrap();
        let reply = f.finalized(&sid).await;
        let msg_id = reply["message_id"].as_str().unwrap().to_owned();

        // 1. ledger.update (upsert) -> ledger.get -> pin.toggle (without expected_seq!) -> ledger.update (delete)
        let up = f
            .service
            .ledger_update(
                &f.admin,
                cmd(
                    "wb-ledger-1",
                    json!({
                        "session_id": sid,
                        "action": "upsert",
                        "kind": "decision",
                        "task_key": "task-1",
                        "status": "active",
                        "content": "Decision: use WAL NORMAL",
                        "is_pinned": false
                    }),
                ),
            )
            .await
            .unwrap();
        let note_id = up["note"]["id"].as_str().unwrap().to_owned();

        let pin_res = f
            .service
            .pin_toggle(
                &f.admin,
                cmd(
                    "wb-pin-1",
                    json!({
                        "session_id": sid,
                        "target_kind": "note",
                        "target_id": note_id,
                        "pinned": true
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(pin_res["pinned"], true);

        let pin_msg = f
            .service
            .pin_toggle(
                &f.admin,
                cmd(
                    "wb-pin-msg",
                    json!({
                        "session_id": sid,
                        "target_kind": "message",
                        "target_id": msg_id,
                        "pinned": true
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(pin_msg["pinned"], true);

        let ledger = f.service.ledger_get(json!({ "session_id": sid })).unwrap();
        assert_eq!(ledger["notes"].as_array().unwrap().len(), 1);
        assert!(ledger["pins"]["notes"].as_array().unwrap().iter().any(|v| v == &note_id));
        assert!(ledger["pins"]["messages"].as_array().unwrap().iter().any(|v| v == &msg_id));

        // 2. h.history (search + read) and h.ledger (read + readonly denial on write)
        let h_search = history_tool_from_store(
            &f.service.store,
            &sid,
            &json!({ "action": "search", "query": "alpha-unique-needle" }),
        )
        .unwrap();
        let hits = h_search["hits"].as_array().unwrap();
        assert!(!hits.is_empty(), "h.history search must find transcript hit: {h_search}");
        let hit_seq: u64 = hits[0]["seq"].as_str().unwrap().parse().unwrap();
        let h_read = history_tool_from_store(
            &f.service.store,
            &sid,
            &json!({ "action": "read", "seq": hit_seq, "max_bytes": 512 }),
        )
        .unwrap();
        assert!(h_read["excerpt"].as_str().unwrap().contains("alpha-unique-needle"));

        let h_led_get = ledger_tool_from_store(
            &f.service.store,
            &f.service.dispatcher,
            &sid,
            &json!({ "action": "get" }),
            true,
        )
        .unwrap();
        assert_eq!(h_led_get["notes"].as_array().unwrap().len(), 1);
        let h_led_ro_err = ledger_tool_from_store(
            &f.service.store,
            &f.service.dispatcher,
            &sid,
            &json!({ "action": "upsert", "content": "nope" }),
            true,
        );
        assert!(matches!(h_led_ro_err, Err(ToolsError::PermissionDenied(_))));

        // 3. session.fork preserves active messages + ledger notes and leaves parent untouched.
        let fork = f
            .service
            .session_fork(
                &f.admin,
                cmd(
                    "wb-fork-1",
                    json!({
                        "session_id": sid,
                        "title": "Forked Branch"
                    }),
                ),
            )
            .await
            .unwrap();
        let forked_sid = fork["session_id"].as_str().unwrap().to_owned();
        assert_ne!(forked_sid, sid);
        assert_eq!(fork["parent_session_id"], sid);
        assert_eq!(fork["title"], "Forked Branch");
        let forked_ledger = f.service.ledger_get(json!({ "session_id": forked_sid })).unwrap();
        assert_eq!(forked_ledger["notes"].as_array().unwrap().len(), 1);

        // 4. ledger.update (delete) removes note cleanly.
        let del = f
            .service
            .ledger_update(
                &f.admin,
                cmd(
                    "wb-ledger-del",
                    json!({
                        "session_id": sid,
                        "action": "delete",
                        "note_id": note_id
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(del["deleted"], true);
        let after = f.service.ledger_get(json!({ "session_id": sid })).unwrap();
        assert!(after["notes"].as_array().unwrap().is_empty());
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forked_session_gives_the_model_the_parent_window_images_and_ledger() {
        use harness_types::{Block, Message, MessageId, PersistentEvent, Provenance, Role};
        let f = Fixture::new();
        let sid = f.create();
        f.service
            .turn_send(
                &f.admin,
                cmd(
                    "fork-src-turn",
                    json!({
                        "session_id": sid,
                        "skip_prefetch": true,
                        "content": [{ "type": "text", "text": "alpha needle" }]
                    }),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;

        // One image message in the parent window and two revisions of one ledger task.
        let store = &f.service.store;
        let image = store.put_blob(b"fork image bytes", "image/png").unwrap();
        let message = Message {
            id: MessageId("with-image".into()),
            seq: 0,
            role: Role::User,
            blocks: vec![Block::Image { blob: image.clone(), alt_text: None }],
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete: true,
            native_items: Vec::new(),
        };
        let content_ref = store.put_blob(&serde_json::to_vec(&message).unwrap(), "application/json").unwrap();
        let event = serde_json::to_value(PersistentEvent::MessageFinalized {
            message_id: message.id,
            role: message.role,
            content_ref,
            extracted_notes: Vec::new(),
            finish: "stop".into(),
            complete: true,
        })
        .unwrap();
        crate::runtime_bridge::persistence::append_internal_event(
            &f.service.dispatcher,
            &sid,
            "message.finalized",
            None,
            event["data"].clone(),
            Some("evt-with-image".into()),
            auth::now_ms(),
        )
        .unwrap();
        store.link_event_blob("evt-with-image", &image.blake3, "output").unwrap();
        for text in ["old", "new"] {
            harness_runtime::rewind::execute_store_record_note(
                store,
                &SessionId::new(&sid),
                &LedgerNoteEntry {
                    id: format!("bridge-ledger-{text}"),
                    kind: "progress".into(),
                    task_key: Some("task".into()),
                    status: Some("active".into()),
                    content: json!({ "task_id": "task", "status": "in_progress", "text": text }).to_string(),
                    evidence_seq: None,
                    is_pinned: false,
                },
            )
            .unwrap();
        }

        use crate::agy_mcp::window::experience::{Pool, EVENT};
        super::super::append_internal_event(&f.service.dispatcher, &sid, EVENT, None,
            json!({"add":[{"n":1,"text":"kept"},{"n":2,"text":"dropped"}]}), None, auth::now_ms()).unwrap();
        super::super::append_internal_event(&f.service.dispatcher, &sid, EVENT, None, json!({"drop":[2]}), None, auth::now_ms()).unwrap();

        let window = |id: &str| {
            harness_runtime::rewind::reconstruct_session_context_from_events(store, &SessionId::new(id))
                .unwrap()
                .window_messages
        };
        let parent: Vec<_> = window(&sid).into_iter().map(|m| (m.role, m.blocks)).collect();
        let fork = f
            .service
            .session_fork(&f.admin, cmd("fork-src", json!({ "session_id": sid })))
            .await
            .unwrap();
        let forked = fork["session_id"].as_str().unwrap().to_owned();
        assert!(parent.len() >= 3);
        assert_eq!(window(&forked).into_iter().map(|m| (m.role, m.blocks)).collect::<Vec<_>>(), parent);
        let ledger = store.read_with(|c| harness_store::queries::latest_bridge_ledger(c, &forked, None)).unwrap();
        assert_eq!(ledger.iter().map(|e| e["text"].as_str().unwrap()).collect::<Vec<_>>(), ["new"]);
        let notes = store.read_with(|c| Pool::load(c, &forked, i64::MAX)).unwrap().snapshot();
        assert_eq!(notes, Some(json!({"add":[{"n":1,"text":"kept"}],"last":2})), "numbers given out before the fork stay taken");

        // The branch still owns the image after its parent is gone.
        f.service
            .session_delete(&f.admin, cmd("fork-src-del", json!({ "session_id": sid, "expected_seq": f.seq(&sid) })))
            .await
            .unwrap();
        assert!(store.get_blob(&image.blake3).unwrap().is_some());
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wired_job_and_daemon_rpcs_and_lifecycle_cleanup() {
        let f = Fixture::new();
        let sid = f.create();
        let _ = f.service.ensure_session(&sid).unwrap();

        // job.list / job.get / job.cancel against persisted + live job.
        let now = auth::now_ms();
        f.service
            .store
            .write_with({
                let sid = sid.clone();
                move |tx, _| {
                    tx.execute(
                        "INSERT INTO job (id, session_id, kind, state, spec_json, created_at_ms, updated_at_ms)
                         VALUES ('job_test_1', ?1, 'exec', 'running', '{\"command\":\"echo hi\"}', ?2, ?2)",
                        (&sid, now),
                    )?;
                    Ok(())
                }
            })
            .unwrap();
        let listed = f.service.job_list(json!({ "session_id": sid })).unwrap();
        assert!(listed["jobs"].as_array().unwrap().iter().any(|j| j["job_id"] == "job_test_1"));
        let fetched = f.service.job_get(json!({ "job_id": "job_test_1" })).unwrap();
        assert_eq!(fetched["job"]["state"], "running");
        let cancelled = f
            .service
            .job_cancel(&f.admin, cmd("wb-job-cancel", json!({ "job_id": "job_test_1" })))
            .unwrap();
        assert_eq!(cancelled["cancelled"], true);
        assert_eq!(cancelled["state"], "cancelled");

        // daemon.list works cleanly on active session.
        let daemons = f.service.daemon_list(json!({ "session_id": sid })).unwrap();
        assert!(daemons["daemons"].is_array());

        // features.set invalid model_overrides fails atomically without committing command_dedupe.
        let bad_feat = f
            .service
            .features_set(
                &f.admin,
                cmd(
                    "feat-atomic-bad",
                    json!({
                        "scope": "machine",
                        "model_overrides": { "invalid_no_slash": { "context_window": 1000 } }
                    }),
                ),
            )
            .await;
        assert!(bad_feat.is_err());
        let dedupe_n: i64 = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM command_dedupe WHERE command_id='feat-atomic-bad'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(dedupe_n, 0, "failed features.set must not commit command_dedupe");

        // session.archive releases ActiveSessionState; session.delete cleans all per-session maps.
        let seq = f.seq(&sid);
        f.service
            .session_archive(
                &f.admin,
                cmd("wb-arch", json!({ "session_id": sid, "expected_seq": seq, "archived": true })),
            )
            .await
            .unwrap();
        assert!(
            !f.service.sessions.lock().unwrap().contains_key(&sid),
            "archiving a session must release ActiveSessionState"
        );

        let seq2 = f.seq(&sid);
        f.service
            .session_delete(
                &f.admin,
                cmd("wb-del", json!({ "session_id": sid, "expected_seq": seq2 })),
            )
            .await
            .unwrap();
        assert!(!f.service.session_init_locks.lock().unwrap().contains_key(&sid));
        assert!(!f.service.session_gates.lock().unwrap().contains_key(&sid));
        assert!(!f.service.usage_projections.lock().unwrap().contains_key(&sid));
        assert!(!f.service.registry.subagent_projections.lock().unwrap().contains_key(&sid));
        assert!(!f.service.registry.safety_window_switch.lock().unwrap().contains(&sid));
    }

    #[test]
    fn auth_constant_time_eq_and_connection_pruning() {
        assert!(auth::constant_time_eq(b"secret123", b"secret123"));
        assert!(!auth::constant_time_eq(b"secret123", b"secret124"));
        assert!(!auth::constant_time_eq(b"short", b"longer"));
        assert!(auth::constant_time_eq_opt(Some("abc"), "abc"));
        assert!(!auth::constant_time_eq_opt(None, "abc"));

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let auth_mgr = auth::Auth::new(store);
        auth_mgr.bootstrap(&"a".repeat(64), auth::now_ms()).unwrap();
        let admin = auth_mgr.local_admin().unwrap();
        let rx = auth_mgr.watch(&admin);
        assert_eq!(auth_mgr.connection_count(&admin), 1);
        drop(rx);
        auth_mgr.prune_disconnected(&admin.id);
        assert_eq!(auth_mgr.connection_count(&admin), 0);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn image_gen_is_gated_by_permissions_under_deny_unapproved() {
        let f = Fixture::new();
        let sid = f
            .service
            .session_create(
                &f.admin,
                cmd(
                    "create-image-deny",
                    json!({
                        "workspace_id": "isolated",
                        "policy_id": "deny_unapproved",
                        "features_override": { "enable_rationale": false }
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = f.service.ensure_session(&sid).unwrap();
        let runner = f.service.sessions.lock().unwrap()[&sid]
            .session_tool_runner
            .clone();
        let res = runner
            .execute(
                harness_types::CallId::new("call-image-deny"),
                "run_code".into(),
                json!({
                    "code": "return h.image_gen({ prompt: 'fox', path: 'fox.png' });"
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(res.is_error, "h.image_gen must be denied under deny_unapproved: {}", res.output);
        assert!(
            res.output.contains("PERMISSION_DENIED"),
            "expected PERMISSION_DENIED from permission gate, got: {}",
            res.output
        );
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn makefun_deliver_is_gated_by_permissions_under_deny_unapproved() {
        let f = Fixture::new();
        let sid = f
            .service
            .session_create(
                &f.admin,
                cmd(
                    "create-deliver-deny",
                    json!({
                        "workspace_id": "isolated",
                        "policy_id": "deny_unapproved",
                        "features_override": { "enable_rationale": false }
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = f.service.ensure_session(&sid).unwrap();
        let runner = f.service.sessions.lock().unwrap()[&sid]
            .session_tool_runner
            .clone();
        let res = runner
            .execute(
                harness_types::CallId::new("call-deliver-deny"),
                "run_code".into(),
                json!({
                    "code": "return h.makefun_deliver({ competition: 'demo', repo: '.' });"
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(res.is_error, "h.makefun_deliver must be denied under deny_unapproved: {}", res.output);
        assert!(
            res.output.contains("PERMISSION_DENIED"),
            "expected PERMISSION_DENIED from permission gate, got: {}",
            res.output
        );
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ledger_update_partial_upsert_preserves_fields_and_parses_string_evidence_seq() {
        let f = Fixture::new();
        let sid = f.create();

        // Creating a new note without content must still fail with INVALID_PARAMS.
        let missing_content = f
            .service
            .ledger_update(
                &f.admin,
                cmd(
                    "lu-missing-content",
                    json!({
                        "session_id": sid,
                        "action": "upsert",
                        "note_id": "nonexistent-note",
                        "status": "done"
                    }),
                ),
            )
            .await;
        assert!(missing_content.is_err());

        // Creating a note with decimal-string evidence_seq succeeds.
        let created = f
            .service
            .ledger_update(
                &f.admin,
                cmd(
                    "lu-create-str-seq",
                    json!({
                        "session_id": sid,
                        "action": "upsert",
                        "kind": "constraint",
                        "task_key": "task-42",
                        "status": "active",
                        "content": "Never break wire compatibility",
                        "evidence_seq": "17",
                        "is_pinned": true
                    }),
                ),
            )
            .await
            .unwrap();
        let note_id = created["note"]["id"].as_str().unwrap().to_owned();
        assert_eq!(created["note"]["evidence_seq"], 17);
        assert_eq!(created["note"]["kind"], "constraint");
        assert_eq!(created["note"]["is_pinned"], true);

        // Partial status toggle omitting content/kind/task_key/evidence_seq/is_pinned preserves them.
        let toggled = f
            .service
            .ledger_update(
                &f.admin,
                cmd(
                    "lu-toggle-status",
                    json!({
                        "session_id": sid,
                        "action": "upsert",
                        "note_id": note_id,
                        "status": "done"
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(toggled["note"]["id"], note_id);
        assert_eq!(toggled["note"]["status"], "done");
        assert_eq!(toggled["note"]["content"], "Never break wire compatibility");
        assert_eq!(toggled["note"]["kind"], "constraint");
        assert_eq!(toggled["note"]["task_key"], "task-42");
        assert_eq!(toggled["note"]["evidence_seq"], 17);
        assert_eq!(toggled["note"]["is_pinned"], true);

        // Shared h.ledger tool helper also preserves omitted fields and accepts string evidence_seq.
        let tool_updated = ledger_tool_from_store(
            &f.service.store,
            &f.service.dispatcher,
            &sid,
            &json!({
                "action": "upsert",
                "note_id": note_id,
                "status": "blocked",
                "evidence_seq": "29"
            }),
            false,
        )
        .unwrap();
        assert_eq!(tool_updated["note"]["status"], "blocked");
        assert_eq!(tool_updated["note"]["content"], "Never break wire compatibility");
        assert_eq!(tool_updated["note"]["kind"], "constraint");
        assert_eq!(tool_updated["note"]["task_key"], "task-42");
        assert_eq!(tool_updated["note"]["evidence_seq"], 29);
        assert_eq!(tool_updated["note"]["is_pinned"], true);

        // Invalid non-numeric evidence_seq is rejected.
        let bad_seq = f
            .service
            .ledger_update(
                &f.admin,
                cmd(
                    "lu-bad-seq",
                    json!({
                        "session_id": sid,
                        "action": "upsert",
                        "note_id": note_id,
                        "evidence_seq": "not-a-number"
                    }),
                ),
            )
            .await;
        assert!(bad_seq.is_err());
    }
}
