//! Notices that end without a turn: unreadable, already read, or for an account that is no longer used.

use super::*;

/// Why this version can never turn the notice into a turn.
pub(super) fn unreadable(row: &JobNotificationRecord) -> Option<serde_json::Error> {
    if row.kind == AUTO_WAKE_KIND {
        if let Err(error) = serde_json::from_str::<AutoHandoff>(&row.payload) {
            return Some(error);
        }
    }
    serde_json::from_str::<JobNotificationPayload>(&row.payload).err()
}

/// Left in the queue, such a notice would end every round before the later ones.
pub(super) fn settle_unreadable(dispatcher: &Dispatcher, row: &JobNotificationRecord, error: &serde_json::Error) {
    let (id, sid, now) = (row.id.clone(), row.session_id.clone(), auth::now_ms());
    let message = format!("notification {id} ({}) cannot be read: {error}", row.kind);
    eprintln!("{message}; session={sid}");
    let payload = json!({"code": "NOTIFICATION_UNREADABLE", "scope": "job.notification", "session_id": sid,
        "message_key": message, "retryable": false, "terminal": false});
    let settled = dispatcher.commit(move |store| {
        store.write_with(move |tx, _| {
            if harness_store::mark_job_notification_delivered_in_tx(tx, &id, now)? {
                let event = NewEvent {
                    event_id: &format!("evt_jnotif_unreadable_{id}"),
                    stream_id: &sid,
                    kind: "error.recorded",
                    at_ms: now,
                    operation_id: None,
                    run_id: None,
                    payload: &payload,
                };
                append_in_tx(tx, &event)?;
            }
            Ok(())
        })?;
        Ok(())
    });
    if let Err(error) = settled {
        eprintln!("could not settle notification {}: {error}", row.id);
    }
}

/// Settle a queued subagent notification card when every underlying child report was
/// already read/acknowledged (e.g. via subagent wait/list) before its wake turn started.
/// Keeps the card intact if any report is still pending (e.g. deferred by quota pause).
pub(in crate::runtime_bridge) fn dismiss_read_subagent_notification(
    dispatcher: &Dispatcher,
    sid: &str,
    lead_id: &str,
    ids: &[String],
    now: i64,
) -> Result<()> {
    let (sid, lead_id, ids) = (sid.to_owned(), lead_id.to_owned(), ids.to_vec());
    dispatcher.commit(move |s| {
        s.write_with(move |tx, _| {
            if harness_store::job_notifications::pending_receipt_indices(tx, &sid, &ids)?.is_empty() {
                cancel_waiting_card(
                    tx,
                    &sid,
                    &lead_id,
                    &format!("evt_jnotif_read_{lead_id}"),
                    "subagent_already_read",
                    now,
                )?;
            }
            Ok(())
        })
        .map_err(Error::from)
    })
}

/// Settle a wrap for an account we no longer use, including any queue card
/// already published by the worker. Do not retract a notification that started a turn.
pub(in crate::runtime_bridge) fn dismiss_rotated_quota_wrap(
    dispatcher: &Dispatcher,
    sid: &str,
    id: &str,
    now: i64,
) -> Result<()> {
    let (sid, id) = (sid.to_owned(), id.to_owned());
    dispatcher.commit(move |s| {
        s.write_with(move |tx, _| {
            if harness_store::mark_job_notification_delivered_in_tx(tx, &id, now)? {
                cancel_waiting_card(tx, &sid, &id, &format!("evt_jnotif_rotated_{id}"), "quota_account_switched", now)?;
            }
            Ok(())
        })
        .map_err(Error::from)
    })
}

/// Take back the card of a queued notification. A notification without a card, and one whose input already reached
/// a turn, stays as it is.
fn cancel_waiting_card(
    tx: &rusqlite::Transaction<'_>,
    sid: &str,
    lead_id: &str,
    event_id: &str,
    reason: &str,
    now: i64,
) -> std::result::Result<(), harness_store::StoreError> {
    let input_id = format!("jinp_{lead_id}");
    let waiting: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM event queued WHERE queued.stream_id=?1 AND queued.event_id=?2 AND NOT EXISTS (
                 SELECT 1 FROM event e INDEXED BY event_stream_type_seq
                 WHERE e.stream_id=queued.stream_id AND e.type IN ('run.started','input.delivered','input.uncertain')
                 AND e.seq>queued.seq
                 AND (json_extract(e.payload_json,'$.input_id')=?3
                      OR EXISTS (SELECT 1 FROM json_each(e.payload_json,'$.input_ids') WHERE value=?3))))",
        (sid, format!("evt_jnotif_{lead_id}"), &input_id),
        |row| row.get(0),
    )?;
    if !waiting || event_exists(tx, event_id)? {
        return Ok(());
    }
    let payload = json!({"input_id": input_id, "message_id": format!("jmsg_{lead_id}"), "reason": reason});
    let cancelled = NewEvent {
        event_id,
        stream_id: sid,
        kind: "input.cancelled",
        at_ms: now,
        operation_id: None,
        run_id: None,
        payload: &payload,
    };
    append_in_tx(tx, &cancelled).map(|_| ())
}

pub(super) fn event_exists(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> std::result::Result<bool, harness_store::StoreError> {
    Ok(tx.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE event_id=?1)", [id], |row| row.get(0))?)
}
