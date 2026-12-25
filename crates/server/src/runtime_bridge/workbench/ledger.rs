//! The notes of a session: pin.toggle, ledger.* and the `h.ledger` helper of run_code.

use super::*;
use harness_context::LedgerNoteEntry;
use harness_runtime::rewind;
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

/// A stored note as the page and the scripts get it.
fn note_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut note = json!({
        "id": row.get::<_, String>("id")?,
        "kind": row.get::<_, String>("kind")?,
        "content": row.get::<_, String>("content")?,
        "is_pinned": row.get::<_, bool>("is_pinned")?,
        "created_at_ms": row.get::<_, i64>("created_at_ms")?,
        "updated_at_ms": row.get::<_, i64>("updated_at_ms")?,
    });
    for key in ["task_key", "status"] {
        if let Some(value) = row.get::<_, Option<String>>(key)? {
            note[key] = json!(value);
        }
    }
    if let Some(seq) = row.get::<_, Option<i64>>("evidence_seq")? {
        note["evidence_seq"] = json!(seq);
    }
    Ok(note)
}

/// Answers `ledger.get` and `h.ledger({ action: "get" })`.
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
                note_json,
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

/// Changes the notes of a session. The actor of a running session does it itself, because it holds them in memory as
/// well. Without one the store is enough: the next actor reads it.
struct Notes<'a> {
    store: &'a Store,
    session: SessionId,
    actor: Option<SessionActorHandle>,
}

type Changed<T> = std::result::Result<T, RuntimeError>;

fn actor_ended<T>(answer: &Changed<T>) -> bool {
    matches!(answer, Err(RuntimeError::ActorClosed))
}

impl Notes<'_> {
    /// Adds a note or replaces the one with the same id. Returns the position of the event.
    async fn record(&self, note: LedgerNoteEntry) -> Changed<u64> {
        if let Some(actor) = &self.actor {
            let answer = actor.record_note(note.clone()).await;
            if !actor_ended(&answer) {
                return answer;
            }
        }
        let events = rewind::execute_store_record_note(self.store, &self.session, &note)?;
        Ok(events.last().map_or(0, |(seq, _)| *seq))
    }

    /// Returns whether the session had the note, and its newest position.
    async fn delete(&self, note_id: &str) -> Changed<(bool, u64)> {
        if let Some(actor) = &self.actor {
            let answer = actor.delete_note(note_id).await;
            if !actor_ended(&answer) {
                return answer;
            }
        }
        let (note, seq) = rewind::execute_store_delete_note(self.store, &self.session, note_id)?;
        Ok((note.is_some(), seq))
    }

    /// Returns the position of the event.
    async fn pin(&self, note_id: &str, pinned: bool) -> Changed<u64> {
        if let Some(actor) = &self.actor {
            let answer = actor.toggle_pin(PinTargetKind::Note, note_id, pinned).await;
            if !actor_ended(&answer) {
                return answer.map(|outcome| outcome.seq);
            }
        }
        rewind::execute_store_pin_note(self.store, &self.session, note_id, pinned)
    }
}

/// Answers `h.ledger` for a script of the session. `actor` runs that session, where one does.
pub(in crate::runtime_bridge) async fn ledger_tool(
    store: &Store,
    dispatcher: &Dispatcher,
    session_id: &str,
    actor: Option<SessionActorHandle>,
    args: &Value,
    readonly: bool,
) -> std::result::Result<Value, ToolsError> {
    let invalid = ToolsError::InvalidArgument;
    let action = match args.get("action").and_then(Value::as_str).unwrap_or("get") {
        "get" | "read" | "list" => {
            return ledger_get_from_store(store, session_id, args)
                .map_err(|e| invalid(format!("h.ledger get failed: {}", e.message)));
        }
        "append" => "upsert",
        action @ ("upsert" | "delete" | "pin") => action,
        other => {
            return Err(invalid(format!("unsupported h.ledger action '{other}'; expected get|upsert|delete|pin")));
        }
    };
    if readonly {
        return Err(ToolsError::PermissionDenied(
            "PERMISSION_DENIED: mutating h.ledger is not available in a readonly session".into(),
        ));
    }
    let failed = |error: RuntimeError| invalid(format!("h.ledger {action} failed: {error}"));
    let note_id = || {
        let id = args.get("note_id").or_else(|| args.get("id")).and_then(Value::as_str).filter(|id| valid_id(id));
        id.ok_or_else(|| invalid(format!("h.ledger {action} requires 'note_id'")))
    };
    let notes = Notes { store, session: SessionId::new(session_id), actor };
    let reply = match action {
        "delete" => {
            let (deleted, seq) = notes.delete(note_id()?).await.map_err(failed)?;
            json!({ "session_id": session_id, "deleted": deleted, "seq": seq.to_string() })
        }
        "pin" => {
            let pinned = args.get("is_pinned").or_else(|| args.get("pinned")).and_then(Value::as_bool).unwrap_or(true);
            let seq = notes.pin(note_id()?, pinned).await.map_err(failed)?;
            json!({ "session_id": session_id, "pinned": pinned, "seq": seq.to_string() })
        }
        _ => {
            let note = build_ledger_upsert_note(store, session_id, args, true)
                .map_err(|e| invalid(format!("h.ledger upsert invalid arguments: {}", e.message)))?;
            let seq = notes.record(note.clone()).await.map_err(failed)?;
            json!({
                "session_id": session_id,
                "note": {
                    "id": note.id,
                    "kind": note.kind,
                    "task_key": note.task_key,
                    "status": note.status,
                    "content": note.content,
                    "evidence_seq": note.evidence_seq,
                    "is_pinned": note.is_pinned,
                    "updated_at_ms": auth::now_ms(),
                },
                "seq": seq.to_string(),
            })
        }
    };
    // Sends the new events to the page: neither the actor nor the store knows who listens.
    let _ = dispatcher.commit(|_| Ok(()));
    Ok(reply)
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

        persistence::accept(
            &self.dispatcher,
            &cmd,
            json!({
                "session_id": outcome.session_id.as_str(),
                "target_kind": outcome.target_kind,
                "target_id": outcome.target_id,
                "pinned": outcome.pinned,
                "changed": outcome.changed,
                "seq": outcome.seq.to_string(),
            }),
        )
    }

    /// `ledger.get` — read session ledger notes and pinned items.
    pub fn ledger_get(&self, params: Value) -> Result<Value> {
        let sid = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        ledger_get_from_store(&self.store, sid, &params)
    }

    /// `ledger.update`: adds, changes, deletes or pins a note.
    pub async fn ledger_update(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "ledger.update", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let sid = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s) && *s != "global")
            .ok_or_else(Error::invalid)?;
        let action = params.get("action").and_then(Value::as_str).unwrap_or("upsert");
        if !matches!(action, "upsert" | "delete" | "pin") {
            return Err(Error::invalid());
        }
        let note_id =
            || params.get("note_id").and_then(Value::as_str).filter(|id| valid_id(id)).ok_or_else(Error::invalid);

        let _gate = self.lock_session_gate_undrained(sid).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        // A deletion does not start the session: only a running one holds the note in memory.
        let actor = if action == "delete" { self.live_handle(sid) } else { Some(self.ensure_session(sid)?) };
        let notes = Notes { store: &self.store, session: SessionId::new(sid), actor };
        let reply = match action {
            "delete" => {
                let (deleted, seq) = notes.delete(note_id()?).await.map_err(runtime_rpc_error)?;
                json!({ "session_id": sid, "deleted": deleted, "seq": seq.to_string() })
            }
            "pin" => {
                let note_id = note_id()?;
                let pinned = params.get("is_pinned").and_then(Value::as_bool).ok_or_else(Error::invalid)?;
                let seq = notes.pin(note_id, pinned).await.map_err(runtime_rpc_error)?;
                json!({ "session_id": sid, "note": { "id": note_id, "is_pinned": pinned }, "seq": seq.to_string() })
            }
            _ => {
                let note = build_ledger_upsert_note(&self.store, sid, &params, false)?;
                let id = note.id.clone();
                let seq = notes.record(note).await.map_err(runtime_rpc_error)?;
                let stored = self.store.read_with(|c| {
                    let sql = "SELECT * FROM ledger_note WHERE session_id=?1 AND id=?2";
                    Ok(c.query_row(sql, [sid, id.as_str()], note_json)?)
                })?;
                json!({ "session_id": sid, "note": stored, "seq": seq.to_string() })
            }
        };
        persistence::accept(&self.dispatcher, &cmd, reply)
    }
}

#[cfg(test)]
mod tests;
