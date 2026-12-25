//! The notes of a session: pin.toggle, ledger.* and the `h.ledger` helper of run_code.

use super::*;
use harness_context::LedgerNoteEntry;
use harness_tools::ToolsError;
use harness_types::events::PinTargetKind;
use serde::Deserialize;

#[derive(Deserialize)]
struct PinToggleRequest {
    session_id: String,
    #[serde(default)]
    expected_seq: Option<String>,
    target_kind: PinTargetKind,
    target_id: String,
    pinned: bool,
}

fn valid_note_kind(kind: &str) -> bool {
    matches!(kind, "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice")
}

fn valid_note_status(status: &str) -> bool {
    matches!(status, "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence")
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
    let raw_note_id = params.get("note_id").or_else(|| if accept_tool_aliases { params.get("id") } else { None });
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

    let note_id = explicit_note_id
        .unwrap_or_else(|| format!("note_{}", auth::random_secret().unwrap_or_else(|_| auth::now_ms().to_string())));

    let raw_content = params.get("content").or_else(|| if accept_tool_aliases { params.get("text") } else { None });
    let content = match raw_content {
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 32 * 1024)
            .ok_or_else(Error::invalid)?
            .to_owned(),
        None => {
            existing.as_ref().map(|e| e.content.clone()).filter(|s| !s.trim().is_empty()).ok_or_else(Error::invalid)?
        }
    };

    let kind = match params.get("kind") {
        Some(Value::Null) | None => existing.as_ref().map(|e| e.kind.clone()).unwrap_or_else(|| "progress".to_owned()),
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

    let raw_task_key =
        params.get("task_key").or_else(|| if accept_tool_aliases { params.get("task_id") } else { None });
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

    let raw_pinned = params.get("is_pinned").or_else(|| if accept_tool_aliases { params.get("pinned") } else { None });
    let is_pinned = match raw_pinned {
        None | Some(Value::Null) => existing.as_ref().map(|e| e.is_pinned).unwrap_or(false),
        Some(v) => v.as_bool().ok_or_else(Error::invalid)?,
    };

    Ok(LedgerNoteEntry { id: note_id, kind, task_key, status, content, evidence_seq, is_pinned })
}

/// Shared read-only ledger projection used by both `ledger.get` RPC and `h.ledger({ action: "get" })`.
pub(super) fn ledger_get_from_store(store: &Store, sid: &str, params: &Value) -> Result<Value> {
    if !valid_id(sid) || sid == "global" {
        return Err(Error::invalid());
    }
    let kind_filter = params.get("kind").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);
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
    let pinned_only = params.get("pinned_only").and_then(Value::as_bool).unwrap_or(false);
    let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 500) as i64;
    let sid_owned = sid.to_owned();
    store
        .read_with(move |c| {
            let exists: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state<>'deleted')",
                [&sid_owned],
                |r| r.get(0),
            )?;
            if !exists {
                return Err(harness_store::StoreError::NotFound { entity: "session", id: sid_owned });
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
                (&sid_owned, kind_filter.as_deref(), task_filter.as_deref(), i64::from(pinned_only), limit),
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

            let mut msg_q =
                c.prepare("SELECT id FROM message WHERE session_id=?1 AND is_pinned=1 ORDER BY finalized_seq ASC")?;
            let pinned_messages: Vec<String> =
                msg_q.query_map([&sid_owned], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;

            let mut file_q = c.prepare(
            "SELECT path_display FROM file_workset WHERE session_id=?1 AND is_pinned=1 ORDER BY last_touched_seq DESC",
        )?;
            let pinned_files: Vec<String> =
                file_q.query_map([&sid_owned], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;

            let mut note_q = c.prepare(
                "SELECT id FROM ledger_note WHERE session_id=?1 AND is_pinned=1 ORDER BY updated_at_ms DESC",
            )?;
            let pinned_notes: Vec<String> =
                note_q.query_map([&sid_owned], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;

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

/// Shared run_code `h.ledger` handler (read + write within the current session).
pub(in crate::runtime_bridge) fn ledger_tool_from_store(
    store: &Store,
    dispatcher: &Dispatcher,
    session_id: &str,
    args: &Value,
    readonly: bool,
) -> std::result::Result<Value, ToolsError> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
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
            let events = harness_runtime::execute_store_record_note(store, &SessionId::new(session_id), &note)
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
                            let cur: u64 =
                                tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&sid], |r| r.get(0))?;
                            return Ok((false, cur));
                        };
                        tx.execute("DELETE FROM ledger_note WHERE session_id=?1 AND id=?2", (&sid, &note_id))?;
                        let next_seq: i64 =
                            tx.query_row("SELECT last_seq + 1 FROM stream WHERE id=?1", [&sid], |r| r.get(0))?;
                        tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (next_seq, &sid))?;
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
            let pinned = args.get("is_pinned").or_else(|| args.get("pinned")).and_then(Value::as_bool).unwrap_or(true);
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
                            return Err(harness_store::StoreError::NotFound { entity: "ledger_note", id: note_id });
                        }
                        let next_seq: i64 =
                            tx.query_row("SELECT last_seq + 1 FROM stream WHERE id=?1", [&sid], |r| r.get(0))?;
                        tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (next_seq, &sid))?;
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
        let expected_seq = req.expected_seq.as_deref().map(decimal).transpose()?;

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
        let outcome =
            handle.toggle_pin(req.target_kind, req.target_id.clone(), req.pinned).await.map_err(runtime_rpc_error)?;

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
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    let gseq: u64 = tx.query_row(
                        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                        [],
                        |r| r.get(0),
                    )?;
                    insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })
    }

    /// `ledger.get` — read session ledger notes and pinned items.
    pub fn ledger_get(&self, params: Value) -> Result<Value> {
        let sid = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?;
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
        let action = params.get("action").and_then(Value::as_str).unwrap_or("upsert").to_owned();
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
                let is_pinned = params.get("is_pinned").and_then(Value::as_bool).ok_or_else(Error::invalid)?;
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
                                let cur: u64 =
                                    tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&sid_tx], |r| r.get(0))?;
                                return Ok((false, cur));
                            };
                            tx.execute("DELETE FROM ledger_note WHERE session_id=?1 AND id=?2", (&sid_tx, &nid_tx))?;
                            let next_seq: i64 =
                                tx.query_row("SELECT last_seq + 1 FROM stream WHERE id=?1", [&sid_tx], |r| r.get(0))?;
                            tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (next_seq, &sid_tx))?;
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
                    let seq: u64 = c.query_row("SELECT last_seq FROM stream WHERE id=?1", [&sid_seq], |r| r.get(0))?;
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
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    let gseq: u64 = tx.query_row(
                        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                        [],
                        |r| r.get(0),
                    )?;
                    insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })
    }
}
