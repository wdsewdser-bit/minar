//! Durable runtime events, idempotent commands, and RPC error mapping.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

macro_rules! query_dedupe_in_tx {
    ($tx:expr, $cmd:expr) => {{
        let cmd: &IdempotentCommand = $cmd;
        let mut q = $tx.prepare(
            "SELECT accepted_result_json FROM command_dedupe WHERE device_id=?1 AND command_id=?2",
        )?;
        let mut rows = q.query((cmd.device_id.as_str(), cmd.command_id.as_str()))?;
        let out: std::result::Result<Option<Value>, harness_store::StoreError> =
            if let Some(r) = rows.next()? {
                let s: String = r.get(0)?;
                let val: Value = serde_json::from_str(&s)?;
                Ok(Some(val))
            } else {
                Ok(None)
            };
        out
    }};
}

macro_rules! insert_dedupe_in_tx {
    ($tx:expr, $cmd:expr, $gseq:expr, $accepted_result_json:expr) => {{
        let cmd: &IdempotentCommand = $cmd;
        let gseq_u64: u64 = $gseq;
        let acc_str: &str = $accepted_result_json;
        $tx.execute(
            "INSERT OR IGNORE INTO command_dedupe (
                device_id, command_id, method, params_hash, accepted_result_json, accepted_gseq, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            (
                cmd.device_id.as_str(),
                cmd.command_id.as_str(),
                &cmd.method,
                &cmd.params_hash,
                acc_str,
                gseq_u64 as i64,
                cmd.created_at_ms,
            ),
        )
    }};
}

pub(super) fn record_runtime_error(
    dispatcher: &Dispatcher,
    session_id: &str,
    run_id: Option<&str>,
    phase: &str,
    error: &str,
) {
    eprintln!("runtime {phase} failed for {session_id}: {error}");
    if let Err(e) = append_internal_event(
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

/// 运行时错误映射保留协议错误类别 / Preserve protocol rejection classes.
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
        RuntimeError::InvalidArgument(message)
            if message.starts_with("UNREACHABLE_FILE_CHECKPOINT") =>
        {
            Error::rpc(-32019, "UNREACHABLE_FILE_CHECKPOINT")
        }
        RuntimeError::InvalidArgument(_) => Error::invalid(),
        RuntimeError::Rejected(_) => Error::rpc(-32019, "VALIDATION_FAILED"),
        _ => Error::internal(),
    }
}

pub(super) fn lookup_dedupe(store: &Store, cmd: &IdempotentCommand) -> Result<Option<Value>> {
    let dev = cmd.device_id.as_str().to_owned();
    let cid = cmd.command_id.as_str().to_owned();
    let found: Option<(String,String,String)> = store.read_with(move |c| {
        let mut q = c.prepare(
            "SELECT accepted_result_json,params_hash,method FROM command_dedupe WHERE device_id=?1 AND command_id=?2",
        )?;
        let mut rows = q.query((&dev, &cid))?;
        Ok(if let Some(r) = rows.next()? {
            Some((r.get(0)?,r.get(1)?,r.get(2)?))
        } else {
            None
        })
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

// Best-effort events must still leave a diagnostic when persistence fails.
pub(crate) fn append_observed_event(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
) {
    if let Err(e) = append_internal_event(
        dispatcher, stream_id, event_type, run_id, payload, event_id, at_ms,
    ) {
        record_runtime_error(dispatcher, stream_id, run_id, event_type, &e.to_string());
    }
}

pub(crate) fn append_internal_event(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
) -> Result<u64> {
    append_event(dispatcher, stream_id, event_type, run_id, payload, event_id, at_ms, false, None)
}

// The stream can be dropped while the blocking job is queued. Check inside the
// writer transaction so a cancelled job cannot append past later terminal writes.
pub(super) fn append_stream_event(
    dispatcher: &Dispatcher, sid: &str, kind: &str, run: &str, payload: Value, at_ms: i64,
    stream_open: &Arc<AtomicBool>,
) -> bool {
    match append_event(dispatcher, sid, kind, Some(run), payload, None, at_ms, false, Some(stream_open)) {
        Ok(seq) => seq != 0,
        Err(error) => {
            record_runtime_error(dispatcher, sid, Some(run), kind, &error.to_string());
            false
        }
    }
}

#[derive(Clone)]
struct PreparedEvent {
    evt_id: String,
    at_ms: i64,
    sid: String,
    etype: String,
    rid: Option<String>,
    payload: Value,
    payload_str: String,
}

impl PreparedEvent {
    fn new(stream_id: &str, event_type: &str, run_id: Option<&str>, payload: Value,
           event_id: Option<String>, at_ms: i64) -> Result<Self> {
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
            payload_str: serde_json::to_string(&payload)?,
            payload,
        })
    }

    fn insert(&self, tx: &rusqlite::Transaction<'_>) -> std::result::Result<i64, harness_store::StoreError> {
        let Self { evt_id, sid, etype, rid, payload, payload_str, at_ms } = self;
        let current_seq: i64 = tx.query_row(
            "SELECT last_seq FROM stream WHERE id = ?1",
            [sid],
            |r| r.get(0),
        )?;
        let next_seq = current_seq + 1;
        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq, sid),
        )?;
        tx.execute(
            "INSERT INTO event (
                event_id, stream_id, seq, type, event_version, at_ms,
                operation_id, run_id, payload_json
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL, ?6, ?7)",
            (evt_id, sid, next_seq, etype, at_ms, rid, payload_str),
        )?;

        harness_store::link_event_blobs_in_tx(tx, evt_id, payload)?;
        if etype == "message.part" {
            if let Some(run) = rid.as_deref() {
                harness_store::part_compaction::mark_pending(tx,sid,run)?;
            }
        }
        if let Err(e) = harness_store::metering::project_event_in_tx(tx, sid, etype, rid.as_deref(), payload, *at_ms) {
            eprintln!("metering {etype} transaction failed for {sid}: {e}");
            return Err(e);
        }
        Ok(next_seq)
    }
}

// Keep the original rows, timestamps, seq/gseq and pending-compaction marks.
// Only the SQLite commit is shared. No stream ownership is held by the writer.
pub(super) fn queue_message_part(
    dispatcher: &Dispatcher, sid: &str, run: &str, payload: Value,
    failure: Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let event = PreparedEvent::new(sid, "message.part", Some(run), payload, None, auth::now_ms())?;
    dispatcher.enqueue_stream_part(move |tx| event.insert(tx).map(|_| ()), move |result| {
        if let Err(error) = result {
            failure.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| error.to_string());
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn append_event(
    dispatcher: &Dispatcher, stream_id: &str, event_type: &str, run_id: Option<&str>,
    payload: Value, event_id: Option<String>, at_ms: i64, compact_finished: bool,
    stream_open: Option<&Arc<AtomicBool>>,
) -> Result<u64> {
    let event = PreparedEvent::new(stream_id, event_type, run_id, payload, event_id, at_ms)?;
    dispatcher.commit(move |store| {
        let write = |event: PreparedEvent, compaction_rolled_back: Option<Arc<AtomicBool>>| {
            let stream_open = stream_open.cloned();
            store.write_with(move |tx, _| {
                if stream_open.as_ref().is_some_and(|open| !open.load(Ordering::Acquire)) {
                    return Ok(0);
                }
                let next_seq = event.insert(tx)?;
                let PreparedEvent { sid, etype, rid, payload_str, .. } = event;
                if etype == "run.started" {
                    tx.execute("UPDATE session SET state='running',active_tier=COALESCE(json_extract(?3,'$.tier'),active_tier),updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,&sid,&payload_str))?;
                } else if etype == "run.finished" {
                    tx.execute("UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?2 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,&sid))?;
                }

                if let (Some(rolled_back), Some(run)) = (compaction_rolled_back.as_ref(), rid.as_deref()) {
                    // Publish the ordinary terminal only after compaction has settled.
                    let compaction = (|| -> std::result::Result<(), harness_store::StoreError> {
                        tx.execute_batch("SAVEPOINT compact_finished_parts")?;
                        if let Err(error) = harness_store::part_compaction::compact_pending(tx, &sid, run) {
                            if tx.is_autocommit() { return Err(error); }
                            tx.execute_batch("ROLLBACK TO compact_finished_parts")?;
                            eprintln!("part compaction failed for {sid}/{run}; will retry at startup: {error}");
                        }
                        tx.execute_batch("RELEASE compact_finished_parts")?;
                        Ok(())
                    })();
                    if let Err(error) = compaction {
                        if tx.is_autocommit() {
                            // SQLite rolled back the terminal and savepoint together.
                            rolled_back.store(true, Ordering::Release);
                            eprintln!("part compaction rolled back {sid}/{run}; persisting terminal without compaction: {error}");
                        }
                        return Err(error);
                    }
                }
                Ok(next_seq as u64)
            })
            .map_err(Error::from)
        };
        if !compact_finished {
            return write(event, None);
        }
        let rolled_back = Arc::new(AtomicBool::new(false));
        let result = write(event.clone(), Some(Arc::clone(&rolled_back)));
        if rolled_back.load(Ordering::Acquire) {
            // Wait for the first writer command to finish, then open a fresh
            // transaction. The pending mark predates both.
            write(event, None)
        } else {
            result
        }
    })
}

pub(super) fn compact_turn_parts(dispatcher: &Dispatcher, sid: &str, run: &str) -> Result<()> {
    let (sid,run) = (sid.to_owned(),run.to_owned());
    dispatcher.commit(|store| {
        store.write_with(move |tx, _| harness_store::part_compaction::compact_pending(tx,&sid,&run))?;
        Ok(())
    })
}

/// Persist an ordinary run terminal event. Notification turns commit in the actor.
pub(super) fn append_finished_event(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    payload: Value,
    at_ms: i64,
) -> Result<()> {
    append_event(dispatcher, sid, "run.finished", Some(run), payload, None, at_ms, true, None)?;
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
    append_event(dispatcher, sid, "run.finished", Some(run), payload, None, auth::now_ms(), true, None)?;
    Ok(())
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
    append_internal_event(dispatcher, session_id, event_type, run_id, payload, None, at)?;
    Ok(())
}

pub(super) fn parse_idempotent_command(
    device: &Device,
    method: &str,
    params: &Value,
) -> Result<IdempotentCommand> {
    let command = params.get("command").ok_or_else(Error::invalid)?;
    let id = command
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(Error::invalid)?;
    let at = command
        .get("created_at_ms")
        .and_then(Value::as_i64)
        .ok_or_else(Error::invalid)?;
    let now = auth::now_ms();
    if at > now + 60_000 || at < now - 24 * 3600 * 1000 {
        return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
    }
    let expected_seq = params
        .get("expected_seq")
        .and_then(Value::as_str)
        .map(decimal)
        .transpose()?;
    // command 的时间戳是重试元数据，不属于业务参数 / Retry timestamps are not business parameters.
    let mut business_params = params.clone();
    if let Some(object) = business_params.as_object_mut() {
        object.remove("command");
    }
    let hash = blake3::hash(serde_json::to_string(&business_params)?.as_bytes())
        .to_hex()
        .to_string();
    Ok(IdempotentCommand {
        device_id: DeviceId::new(&device.id),
        command_id: CommandId::new(id),
        method: method.to_owned(),
        params_hash: hash,
        expected_seq,
        created_at_ms: at,
    })
}

pub(super) use {insert_dedupe_in_tx, query_dedupe_in_tx};
