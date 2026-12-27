//! Durable runtime events, idempotent commands, and RPC error mapping.

use super::*;
use harness_store::event_log::{append_projected_in_tx, NewEvent};
use harness_store::StoreError;
use rusqlite::{OptionalExtension, Transaction};

/// The reply an earlier run of `cmd` got, read inside the write that would run it again.
pub(super) fn query_dedupe_in_tx(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
) -> std::result::Result<Option<Value>, StoreError> {
    let reply: Option<String> = tx
        .query_row(
            "SELECT accepted_result_json FROM command_dedupe WHERE device_id=?1 AND command_id=?2",
            (cmd.device_id.as_str(), cmd.command_id.as_str()),
            |row| row.get(0),
        )
        .optional()?;
    Ok(reply.as_deref().map(serde_json::from_str).transpose()?)
}

/// Keep the reply of `cmd` for a repeat of it. `gseq` is the event that the command wrote.
pub(super) fn insert_dedupe_in_tx(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
    gseq: u64,
    accepted: &str,
) -> std::result::Result<usize, StoreError> {
    Ok(tx.execute(
        "INSERT OR IGNORE INTO command_dedupe (
            device_id, command_id, method, params_hash, accepted_result_json, accepted_gseq, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        (
            cmd.device_id.as_str(),
            cmd.command_id.as_str(),
            &cmd.method,
            &cmd.params_hash,
            accepted,
            gseq as i64,
            cmd.created_at_ms,
        ),
    )?)
}

/// Keeps the reply of a command whose work is done, for a repeat of the command, and returns it.
pub(super) fn accept(dispatcher: &Dispatcher, cmd: &IdempotentCommand, reply: Value) -> Result<Value> {
    let cmd = cmd.clone();
    dispatcher
        .commit(move |store| store.write_with(move |tx, _| accept_in_tx(tx, &cmd, |_| Ok(reply))).map_err(Error::from))
}

/// Runs the write of a command that adds no event. A repeat of the command writes nothing and gets the first reply.
pub(super) fn accept_in_tx(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
    write: impl FnOnce(&Transaction<'_>) -> std::result::Result<Value, StoreError>,
) -> std::result::Result<Value, StoreError> {
    if let Some(reply) = query_dedupe_in_tx(tx, cmd)? {
        return Ok(reply);
    }
    let reply = write(tx)?;
    insert_dedupe_only_in_tx(tx, cmd, &reply.to_string())?;
    Ok(reply)
}

/// Like `insert_dedupe_in_tx`, for a command that wrote no event: it refers to the newest event of all streams.
pub(super) fn insert_dedupe_only_in_tx(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
    accepted: &str,
) -> std::result::Result<usize, StoreError> {
    let newest: u64 =
        tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |row| row.get(0))?;
    insert_dedupe_in_tx(tx, cmd, newest, accepted)
}

pub(super) fn record_runtime_error(
    dispatcher: &Dispatcher,
    session_id: &str,
    run_id: Option<&str>,
    phase: &str,
    error: &str,
) {
    eprintln!("runtime {phase} failed for {session_id}: {error}");
    if let Err(e) = commit_event(
        dispatcher,
        session_id,
        "error.recorded",
        run_id,
        json!({"code": "RUNTIME_COMMIT_FAILED", "scope": phase, "session_id": session_id, "run_id": run_id, "message_key": error, "retryable": false, "terminal": true}),
        None,
        auth::now_ms(),
    ) {
        eprintln!("runtime error event commit failed: {e}");
    }
}

/// Preserve protocol rejection classes.
pub(super) fn runtime_rpc_error(e: RuntimeError) -> Error {
    match e {
        RuntimeError::NotFound(_) => Error::not_found(),
        RuntimeError::RevisionConflict { .. } => Error::rpc(-32005, "REVISION_CONFLICT"),
        RuntimeError::SessionBusy => Error::rpc(-32006, "SESSION_BUSY"),
        RuntimeError::InvalidArgument(message) if message.starts_with("NOTHING_TO_REVERT") => {
            Error::rpc(-32019, "NOTHING_TO_REVERT")
        }
        RuntimeError::InvalidArgument(message) if message.starts_with("UNSAFE_REWIND_ANCHOR") => {
            Error::rpc(-32019, "UNSAFE_REWIND_ANCHOR")
        }
        RuntimeError::InvalidArgument(message) if message.starts_with("UNREACHABLE_FILE_CHECKPOINT") => {
            Error::rpc(-32019, "UNREACHABLE_FILE_CHECKPOINT")
        }
        RuntimeError::InvalidArgument(_) => Error::invalid(),
        RuntimeError::Rejected(_) => Error::rpc(-32019, "VALIDATION_FAILED"),
        other => Error::internal_because(other),
    }
}

pub(super) fn lookup_dedupe(store: &Store, cmd: &IdempotentCommand) -> Result<Option<Value>> {
    let dev = cmd.device_id.as_str().to_owned();
    let cid = cmd.command_id.as_str().to_owned();
    let found: Option<(String, String, String)> = store.read_with(move |c| {
        let mut q = c.prepare(
            "SELECT accepted_result_json,params_hash,method FROM command_dedupe WHERE device_id=?1 AND command_id=?2",
        )?;
        let mut rows = q.query((&dev, &cid))?;
        Ok(if let Some(r) = rows.next()? { Some((r.get(0)?, r.get(1)?, r.get(2)?)) } else { None })
    })?;
    if let Some((accepted, hash, method)) = found {
        if hash != cmd.params_hash || method != cmd.method {
            return Err(Error::rpc(-32009, "COMMAND_CONFLICT"));
        }
        Ok(Some(serde_json::from_str(&accepted)?))
    } else {
        Ok(None)
    }
}

pub(super) async fn lookup_dedupe_async(store: &Store, cmd: &IdempotentCommand) -> Result<Option<Value>> {
    let store = store.clone();
    let cmd = cmd.clone();
    crate::blocking(move || lookup_dedupe(&store, &cmd)).await
}

/// Write an event that nothing depends on: a failure is recorded, not returned.
pub(crate) fn observe_event(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
) {
    if let Err(e) = commit_event(dispatcher, stream_id, event_type, run_id, payload, event_id, at_ms) {
        record_runtime_error(dispatcher, stream_id, run_id, event_type, &e.to_string());
    }
}

/// Write an event: durable when it returns, or an error.
pub(crate) fn commit_event(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
) -> Result<u64> {
    let event = PreparedEvent::new(stream_id, event_type, run_id, payload, event_id, at_ms)?;
    dispatcher.commit(|store| store.write_with(move |tx, _| event.apply(tx)).map_err(Error::from))
}

#[derive(Clone)]
struct PreparedEvent {
    evt_id: String,
    at_ms: i64,
    sid: String,
    etype: String,
    rid: Option<String>,
    payload: Value,
}

impl PreparedEvent {
    fn new(
        stream_id: &str,
        event_type: &str,
        run_id: Option<&str>,
        payload: Value,
        event_id: Option<String>,
        at_ms: i64,
    ) -> Result<Self> {
        let evt_id = match event_id {
            Some(id) => id,
            None => format!("evt_{}", auth::random_secret()?),
        };
        Ok(Self {
            at_ms,
            evt_id,
            sid: stream_id.to_owned(),
            etype: event_type.to_owned(),
            rid: run_id.map(str::to_owned),
            payload,
        })
    }

    /// Insert the event together with the session state that follows from it.
    fn apply(&self, tx: &Transaction<'_>) -> std::result::Result<u64, StoreError> {
        let Self { evt_id, sid, etype, rid, payload, at_ms } = self;
        let event = NewEvent {
            event_id: evt_id,
            stream_id: sid,
            kind: etype,
            at_ms: *at_ms,
            operation_id: None,
            run_id: rid.as_deref(),
            payload,
        };
        let seq = append_projected_in_tx(tx, &event)?.seq;
        if etype == "run.started" {
            tx.execute("UPDATE session SET state='running',active_tier=COALESCE(?3,active_tier),updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,sid,payload["tier"].as_str()))?;
        } else if etype == "run.finished" {
            tx.execute("UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?2 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,sid))?;
        }
        Ok(seq)
    }
}

/// A read that may wait for a connection or the disk, off the worker thread.
pub(super) async fn read_off_worker<T: Send + 'static>(
    store: &Store,
    read: impl FnOnce(&rusqlite::Connection) -> std::result::Result<T, StoreError> + Send + 'static,
) -> Result<T> {
    let store = store.clone();
    crate::blocking(move || Ok(store.read_with(read)?)).await
}

/// Queue an event of a running turn without waiting for its commit. It keeps its place among the other writes of
/// the turn, whatever happens to the stream it came from. `done` runs on the writer thread and must not use the store.
pub(super) fn queue_event(
    dispatcher: &Dispatcher,
    sid: &str,
    kind: &str,
    run: &str,
    payload: Value,
    done: impl FnOnce(std::result::Result<(), StoreError>) + Send + 'static,
) -> Result<()> {
    let event = PreparedEvent::new(sid, kind, Some(run), payload, None, auth::now_ms())?;
    dispatcher.enqueue_stream_part(move |tx| event.apply(tx).map(|_| ()), done)
}

/// Wait off the worker thread until all queued events are committed. This also ends the writer's batch window early.
pub(super) async fn flush_queued_events(dispatcher: &Dispatcher) -> Result<()> {
    let dispatcher = dispatcher.clone();
    crate::blocking(move || dispatcher.flush_stream_parts()).await
}

/// `commit_event` for a running turn: durable when it returns, and the worker stays free meanwhile.
pub(super) async fn commit_stream_event(
    dispatcher: &Dispatcher,
    sid: &str,
    kind: &str,
    run: &str,
    payload: Value,
) -> Result<()> {
    let (done, committed) = oneshot::channel();
    queue_event(dispatcher, sid, kind, run, payload, move |result| {
        let _ = done.send(result);
    })?;
    let _ = flush_queued_events(dispatcher).await;
    Ok(committed.await.unwrap_or(Err(StoreError::ChannelClosed))?)
}

/// `observe_event` for a running turn: in order with its other writes, and the worker stays free.
pub(super) async fn observe_stream_event(
    dispatcher: &Dispatcher,
    sid: &str,
    kind: &'static str,
    run: &str,
    payload: Value,
) {
    if let Err(error) = commit_stream_event(dispatcher, sid, kind, run, payload).await {
        record_stream_error(dispatcher, sid, run, kind, error.to_string()).await;
    }
}

/// `record_runtime_error` off the worker thread.
pub(super) async fn record_stream_error(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    phase: &'static str,
    error: String,
) {
    let (dispatcher, sid, run) = (dispatcher.clone(), sid.to_owned(), run.to_owned());
    let recorded = crate::blocking(move || {
        record_runtime_error(&dispatcher, &sid, Some(&run), phase, &error);
        Ok(())
    });
    let _ = recorded.await;
}

/// Queue SQL behind everything already handed to the writer, and wait for its commit off the worker thread.
/// It keeps its place even when the caller is dropped: a cancelled turn never writes after its own end.
pub(crate) async fn write_in_order(
    store: &Store,
    op: impl Fn(&Transaction<'_>) -> std::result::Result<(), StoreError> + Send + 'static,
) -> std::result::Result<(), StoreError> {
    let (done, committed) = oneshot::channel();
    store.enqueue_stream_write(op, move |result| {
        let _ = done.send(result);
    })?;
    let store = store.clone();
    let _ = tokio::task::spawn_blocking(move || store.flush_stream_parts()).await;
    committed.await.unwrap_or(Err(StoreError::ChannelClosed))
}

/// One write per page, so other sessions' writes go in between instead of waiting for a whole long turn.
pub(super) fn pack_turn_parts(dispatcher: &Dispatcher, sid: &str, run: &str) -> Result<()> {
    dispatcher.commit(|store| {
        let mut after = Some(0);
        while let Some(from) = after {
            let (sid, run) = (sid.to_owned(), run.to_owned());
            after = store.write_with(move |tx, _| harness_store::part_packing::pack_pending(tx, &sid, &run, from))?;
        }
        Ok(())
    })
}

/// Persist an ordinary run terminal event. Notification turns commit in the actor.
/// The terminal goes first: folding can take a while, and a failure there only leaves the retry mark.
pub(super) fn commit_run_finished(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    payload: Value,
    at_ms: i64,
) -> Result<()> {
    commit_event(dispatcher, sid, "run.finished", Some(run), payload, None, at_ms)?;
    if let Err(error) = pack_turn_parts(dispatcher, sid, run) {
        eprintln!("part packing failed for {sid}/{run}; will retry at startup: {error}");
    }
    Ok(())
}

pub(super) fn persist_terminal(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    events: &[PersistentEvent],
) -> Result<()> {
    let Some(event) = events.iter().find(|e| matches!(e, PersistentEvent::RunFinished { .. })) else {
        return Ok(());
    };
    let payload = serde_json::to_value(event)?["data"].take();
    commit_run_finished(dispatcher, sid, run, payload, auth::now_ms())
}

pub(super) fn commit_persistent_event(
    dispatcher: &Dispatcher,
    session_id: &str,
    run_id: Option<&str>,
    ev: &PersistentEvent,
) -> Result<()> {
    let val = serde_json::to_value(ev)?;
    let event_type = val.get("type").and_then(Value::as_str).unwrap_or("unknown");
    let payload = val.get("data").cloned().unwrap_or_else(|| json!({}));
    let at = auth::now_ms();
    commit_event(dispatcher, session_id, event_type, run_id, payload, None, at)?;
    Ok(())
}

/// A command may be sent again for a day; a clock may be ahead by a minute.
pub(crate) fn check_command_age(created_at_ms: i64, now: i64) -> Result<()> {
    if created_at_ms > now + 60_000 || created_at_ms < now - 24 * 3600 * 1000 {
        return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
    }
    Ok(())
}

pub(super) fn parse_idempotent_command(device: &Device, method: &str, params: &Value) -> Result<IdempotentCommand> {
    let command = params.get("command").ok_or_else(Error::invalid)?;
    let id = command
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(Error::invalid)?;
    let at = command.get("created_at_ms").and_then(Value::as_i64).ok_or_else(Error::invalid)?;
    let now = auth::now_ms();
    check_command_age(at, now)?;
    let expected_seq = params.get("expected_seq").and_then(Value::as_str).map(decimal).transpose()?;
    // The timestamp of a command is retry metadata, not a business parameter.
    let mut business_params = params.clone();
    if let Some(object) = business_params.as_object_mut() {
        object.remove("command");
    }
    let hash = blake3::hash(serde_json::to_string(&business_params)?.as_bytes()).to_hex().to_string();
    Ok(IdempotentCommand {
        device_id: DeviceId::new(&device.id),
        command_id: CommandId::new(id),
        method: method.to_owned(),
        params_hash: hash,
        expected_seq,
        created_at_ms: at,
    })
}
