//! Durable runtime events, idempotent commands, and RPC error mapping.

use super::*;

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

pub(super) fn append_internal_event(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
) -> Result<u64> {
    append_internal_event_with_notification(
        dispatcher, stream_id, event_type, run_id, payload, event_id, at_ms, None,
    )
}

pub(super) fn append_internal_event_with_notification(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
    job_notification: Option<&str>,
) -> Result<u64> {
    let evt_id = match event_id {
        Some(id) => id,
        None => format!("evt_{}", auth::random_secret()?),
    };
    let sid = stream_id.to_owned();
    let etype = event_type.to_owned();
    let rid = run_id.map(str::to_owned);
    let notif = job_notification.map(str::to_owned);
    let payload_str = serde_json::to_string(&payload)?;
    dispatcher.commit(move |store| {
        store
            .write_with(move |tx, _| {
                let current_seq: i64 = tx.query_row(
                    "SELECT last_seq FROM stream WHERE id = ?1",
                    [&sid],
                    |r| r.get(0),
                )?;
                let next_seq = current_seq + 1;
                tx.execute(
                    "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                    (next_seq, &sid),
                )?;
                tx.execute(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms,
                        operation_id, run_id, payload_json
                     ) VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL, ?6, ?7)",
                    (&evt_id, &sid, next_seq, &etype, at_ms, &rid, &payload_str),
                )?;
                harness_store::link_event_blobs_in_tx(tx, &evt_id, &payload)?;
                if let Err(e) = harness_store::metering::project_event_in_tx(tx, &sid, &etype, rid.as_deref(), &payload, at_ms) {
                    eprintln!("metering {etype} transaction failed for {sid}: {e}");
                    return Err(e);
                }
                if etype == "run.started" {
                    tx.execute("UPDATE session SET state='running',active_tier=COALESCE(json_extract(?3,'$.tier'),active_tier),updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,&sid,&payload_str))?;
                } else if etype == "run.finished" {
                    tx.execute("UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?2 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,&sid))?;
                }
                if let Some(notif_id) = &notif {
                    harness_store::mark_job_notification_delivered_in_tx(tx, notif_id, at_ms)?;
                }
                Ok(next_seq as u64)
            })
            .map_err(Error::from)
    })
}

/// Persist the terminal event and its optional delivery receipt in one transaction.
pub(super) fn persist_terminal(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    events: &[PersistentEvent],
    job_notification: Option<&str>,
) -> Result<()> {
    let Some(event) = events.iter().find(|e| matches!(e, PersistentEvent::RunFinished { .. })) else {
        return if job_notification.is_some() { Err(Error::internal()) } else { Ok(()) };
    };
    commit_event(dispatcher, sid, Some(run), event, job_notification)
}

pub(super) fn commit_persistent_event(
    dispatcher: &Dispatcher,
    session_id: &str,
    run_id: Option<&str>,
    ev: &PersistentEvent,
) -> Result<()> {
    commit_event(dispatcher, session_id, run_id, ev, None)
}

fn commit_event(
    dispatcher: &Dispatcher,
    session_id: &str,
    run_id: Option<&str>,
    ev: &PersistentEvent,
    job_notification: Option<&str>,
) -> Result<()> {
    let val = serde_json::to_value(ev)?;
    let event_type = val.get("type").and_then(Value::as_str).unwrap_or("unknown");
    let payload = val.get("data").cloned().unwrap_or_else(|| json!({}));
    let at = auth::now_ms();
    append_internal_event_with_notification(
        dispatcher, session_id, event_type, run_id, payload, None, at, job_notification,
    )?;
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
