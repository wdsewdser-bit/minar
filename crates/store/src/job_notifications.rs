//! Persistent job completion notification queue (job_notification table).

use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::event_log::{append_in_tx, NewEvent};
use crate::{meta, Store, StoreError};

/// Persistent background job notification row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobNotificationRecord {
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub payload: String,
    pub created_at: i64,
    #[serde(default)]
    pub delivered_at: Option<i64>,
}

pub fn job_wakes_paused(conn: &rusqlite::Connection, sid: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||?1)", [sid], |r| r.get(0))?)
}

/// A failed-wake pause that a later typed quota rejection handed to quota recovery (value "quota").
/// Only quota.* notifications may wake the session then; job/daemon wakes stay paused.
pub fn job_wake_pause_quota_owned(conn: &rusqlite::Connection, sid: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||?1 AND value_json=json_quote('quota'))",
        [sid],
        |r| r.get(0),
    )?)
}

/// Pause check for quota automation: a quota-owned pause does not block quota recovery.
pub fn job_wakes_paused_for_quota(conn: &rusqlite::Connection, sid: &str) -> Result<bool, StoreError> {
    Ok(job_wakes_paused(conn, sid)? && !job_wake_pause_quota_owned(conn, sid)?)
}

/// How long a session rests after its first failed wake, after the second one in a row and so on. After the last rest it
/// waits for the user.
const WAKE_RETRY_DELAYS_SECS: [i64; 8] = [30, 120, 300, 900, 1800, 1800, 1800, 1800];

/// How long nothing may wake a session after a wake that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakePause {
    UntilUser,
    /// The trouble can pass by itself: the session is woken again at this time.
    Until(i64),
}

fn wake_failures_key(sid: &str) -> String {
    format!("job_wake_failures:{sid}")
}

/// The pause after one more wake that failed for a reason that can pass.
pub fn next_wake_pause(conn: &rusqlite::Connection, sid: &str, now_ms: i64) -> Result<WakePause, StoreError> {
    let failures = meta::get::<usize>(conn, &wake_failures_key(sid))?.unwrap_or(0);
    let delay = WAKE_RETRY_DELAYS_SECS.get(failures);
    Ok(delay.map_or(WakePause::UntilUser, |secs| WakePause::Until(now_ms + secs * 1000)))
}

pub fn pause_wakes_in_tx(tx: &Transaction<'_>, sid: &str, pause: WakePause) -> Result<(), StoreError> {
    let key = format!("job_wake_paused:{sid}");
    let WakePause::Until(at_ms) = pause else { return meta::set(tx, &key, &true) };
    let failures = meta::get::<usize>(tx, &wake_failures_key(sid))?.unwrap_or(0);
    meta::set(tx, &wake_failures_key(sid), &(failures + 1))?;
    meta::set(tx, &key, &json!({ "retry_at_ms": at_ms }))
}

/// A turn worked: the next failed wake is the first one again.
pub fn forget_wake_failures_in_tx(tx: &Transaction<'_>, sid: &str) -> Result<(), StoreError> {
    meta::delete(tx, &wake_failures_key(sid)).map(drop)
}

/// When a paused session is woken again. None if it is not paused or waits for the user or for its quota.
pub fn wake_retry_at(conn: &rusqlite::Connection, sid: &str) -> Result<Option<i64>, StoreError> {
    let sql = "SELECT json_extract(value_json,'$.retry_at_ms') FROM meta WHERE key='job_wake_paused:'||?1";
    Ok(conn.query_row(sql, [sid], |r| r.get(0)).optional()?.flatten())
}

/// Ends a pause whose time is over. Returns whether it did.
pub fn end_due_wake_pause_in_tx(tx: &Transaction<'_>, sid: &str, now_ms: i64) -> Result<bool, StoreError> {
    let sql = "DELETE FROM meta WHERE key='job_wake_paused:'||?1 AND json_extract(value_json,'$.retry_at_ms')<=?2";
    Ok(tx.execute(sql, (sid, now_ms))? != 0)
}

pub fn pending_receipt_indices(
    conn: &rusqlite::Connection,
    sid: &str,
    ids: &[String],
) -> Result<Vec<usize>, StoreError> {
    let mut query=conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM job_notification WHERE session_id=?1 AND id=?2 AND delivered_at IS NULL AND NOT COALESCE(json_extract(payload,'$.deferred_until_user'),0))")?;
    let mut keep = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        if query.query_row((sid, id), |r| r.get::<_, bool>(0))? {
            keep.push(index);
        }
    }
    Ok(keep)
}

/// Check durable eligibility both when admitting and when starting a queued notification.
pub fn job_wake_allowed(
    conn: &rusqlite::Connection,
    sid: &str,
    ids: &[String],
    route: Option<(&str, &str, &str)>,
    is_resume: bool,
    now: i64,
) -> Result<bool, StoreError> {
    let quota_only = job_wakes_paused(conn, sid)?;
    if quota_only && !job_wake_pause_quota_owned(conn, sid)? {
        return Ok(false);
    }
    // Receipt-only turns must not spend the old account between a native
    // Persistent wrap and its durable resume. The same check runs again at
    // actor start, including for receipts queued before the pause.
    let mut receipt = false;
    let mut pending = conn.prepare_cached("SELECT kind FROM job_notification
        WHERE id=?1 AND session_id=?2 AND delivered_at IS NULL AND NOT COALESCE(json_extract(payload,'$.deferred_until_user'),0)")?;
    for id in ids {
        let kind: Option<String> = pending.query_row((id, sid), |r| r.get(0)).optional()?;
        let Some(kind) = kind else {
            return Ok(false);
        };
        if quota_only && !kind.starts_with("quota.") {
            return Ok(false);
        }
        receipt |= delivers_at_tool_boundary(&kind);
    }
    // route = (account, provider, model). A session's own rejection covers its account; a peer's only the same model.
    if let Some((account, provider, model)) = route {
        let blocked: bool = conn.query_row(
            "SELECT COALESCE((SELECT json_extract(value_json,'$.enabled')
            FROM meta WHERE key='quota_automation_settings'),1) AND (
            EXISTS(SELECT 1 FROM quota_wait WHERE account=?2 AND rejected=1 AND (session_id=?1
                OR (provider_id=?5 AND model_id=?6 AND reset_at_ms>?3)))
            OR (NOT ?4 AND EXISTS(SELECT 1 FROM job_notification n WHERE n.session_id=?1 AND n.kind='quota.resume'
                AND n.delivered_at IS NULL AND json_extract(n.payload,'$.quota_account')=?2
                AND NOT EXISTS(SELECT 1 FROM event e INDEXED BY event_stream_type_seq
                    WHERE e.stream_id=?1 AND e.type='run.started'
                    AND EXISTS(SELECT 1 FROM json_each(e.payload_json,'$.input_ids') WHERE value='jinp_'||n.id))))
            OR (NOT ?4 AND ?7 AND ?5='chatgpt' AND EXISTS(SELECT 1 FROM quota_wait w
                JOIN session s ON s.id=w.session_id
                WHERE w.session_id=?1 AND w.account=?2 AND w.provider_id=?5 AND w.model_id=?6
                  AND w.rejected=0 AND w.reset_at_ms>?3 AND s.parent_session_id IS NULL
                  AND s.backend_id=?5 AND s.model_id=?6 AND s.current_thinking='persistent'))) ",
            (sid, account, now, is_resume, provider, model, receipt),
            |r| r.get(0),
        )?;
        if blocked {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A quota.resume whose input already opened a run has been consumed, even if that run
/// failed and left it unacknowledged. Settle it so it no longer pends.
pub fn settle_consumed_quota_resumes_in_tx(tx: &Transaction<'_>, sid: &str, at_ms: i64) -> Result<usize, StoreError> {
    Ok(tx.execute(
        "UPDATE job_notification AS n SET delivered_at=?2
        WHERE n.session_id=?1 AND n.kind='quota.resume' AND n.delivered_at IS NULL
          AND EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?1 AND e.type='run.started'
            AND EXISTS(SELECT 1 FROM json_each(e.payload_json,'$.input_ids') WHERE value='jinp_'||n.id))",
        params![sid, at_ms],
    )?)
}

/// Keep old receipts in the inbox after a user stop without allowing them to open a turn.
/// The sequence fences durable work; the timestamp covers jobs without a run or dispatch ID.
pub fn fence_stopped_job_wakes_in_tx(
    tx: &Transaction<'_>,
    sid: &str,
    run_id: &str,
    at_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO meta(key,value_json)
        SELECT 'job_stop_fence:'||id,json_object('through_seq',last_seq,'run_id',?2,'at_ms',?3) FROM stream WHERE id=?1
        ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
        (sid, run_id, at_ms),
    )?;
    tx.execute(
        "UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
        WHERE session_id=?1 AND delivered_at IS NULL AND (kind LIKE 'job.%' OR kind='daemon')",
        [sid],
    )?;
    Ok(())
}

/// Whether the notice reports a background job. Such a notice may follow the current tool batch, child results included.
pub fn delivers_at_tool_boundary(kind: &str) -> bool {
    kind == "daemon" || kind.starts_with("job.")
}

/// A notice about a message between a session and one of its children, apart from the results of children.
pub const SUBAGENT_MESSAGE_KIND: &str = "job.subagent_message";

/// Enqueue notification in tx, deduplicated by id.
pub fn enqueue_job_notification_in_tx(
    tx: &Transaction<'_>,
    id: &str,
    session_id: &str,
    kind: &str,
    payload: &str,
    created_at: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "INSERT INTO job_notification (id, session_id, kind, payload, created_at, delivered_at)
         VALUES (?1, ?2, ?3,
            CASE WHEN (?3 LIKE 'job.%' OR ?3='daemon') AND EXISTS (
              SELECT 1 FROM meta f WHERE f.key='job_stop_fence:'||?2 AND (
                json_extract(?4,'$.dispatch_seq')<=json_extract(f.value_json,'$.through_seq')
                OR json_extract(?4,'$.origin_run_id')=json_extract(f.value_json,'$.run_id')
                OR EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?2 AND e.type='run.started'
                  AND e.run_id=json_extract(?4,'$.origin_run_id') AND e.seq<=json_extract(f.value_json,'$.through_seq'))
                OR json_extract(?4,'$.origin_started_at_ms')<=json_extract(f.value_json,'$.at_ms')
              )
            ) THEN json_set(?4,'$.deferred_until_user',json('true')) ELSE ?4 END, ?5, NULL)
         ON CONFLICT(id) DO NOTHING",
        params![id, session_id, kind, payload, created_at],
    )?;
    Ok(changed > 0)
}

/// Mark notification delivered atomically within tx.
pub fn mark_job_notification_delivered_in_tx(
    tx: &Transaction<'_>,
    id: &str,
    delivered_at: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE job_notification
         SET delivered_at = ?1
         WHERE id = ?2 AND delivered_at IS NULL",
        params![delivered_at, id],
    )?;
    Ok(changed > 0)
}

/// Settle old child results even when the newer run has not finished yet.
fn supersede_subagent_notifications(tx: &Transaction<'_>, sid: &str, at_ms: i64) -> Result<(), StoreError> {
    tx.execute("UPDATE job_notification AS n
        SET delivered_at=?2, payload=json_set(payload,'$.superseded',json('true'))
        WHERE n.session_id=?1 AND n.kind='job.subagent' AND n.delivered_at IS NULL
          AND EXISTS (SELECT 1 FROM job AS older JOIN job AS newer ON newer.session_id=older.session_id
            AND newer.kind='subagent' AND json_extract(newer.spec_json,'$.child_id')=json_extract(older.spec_json,'$.child_id')
            AND (newer.created_at_ms,newer.rowid)>(older.created_at_ms,older.rowid)
            AND NOT COALESCE(json_extract(newer.spec_json,'$.rollback_cancel'),0)
            WHERE older.id=substr(n.id,length('notif-subagent-')+1)
              AND n.id='notif-subagent-'||older.id AND older.session_id=n.session_id AND older.kind='subagent')",
        params![sid, at_ms])?;
    Ok(())
}

fn notification_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobNotificationRecord> {
    Ok(JobNotificationRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        kind: row.get(2)?,
        payload: row.get(3)?,
        created_at: row.get(4)?,
        delivered_at: row.get(5)?,
    })
}

/// Record which user message actually received the deferred result.
pub fn mark_deferred_job_notification_delivered(
    tx: &Transaction<'_>,
    sid: &str,
    id: &str,
    delivered_at: i64,
    message_id: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE job_notification SET delivered_at=?3,
        payload=json_set(json_remove(payload,'$.deferred_rewind_message_id'),'$.deferred_delivery_message_id',?4)
        WHERE session_id=?1 AND id=?2 AND delivered_at IS NULL",
        params![sid, id, delivered_at, message_id],
    )?;
    Ok(())
}

/// Reopen deferred deliveries discarded by this context cut, then withdraw invalid origins.
/// Rows without delivery provenance (including automatic wakes) are deliberately not reopened.
pub fn rewind_deferred_job_notifications(
    tx: &Transaction<'_>,
    sid: &str,
    cutoff: u64,
    at: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE job_notification SET delivered_at=NULL,
        payload=json_set(json_remove(payload,'$.deferred_delivery_message_id'),'$.deferred_until_user',json('true'),
                         '$.deferred_rewind_message_id',json_extract(payload,'$.deferred_delivery_message_id'))
        WHERE session_id=?1 AND delivered_at IS NOT NULL AND NOT COALESCE(json_extract(payload,'$.withdrawn'),0)
          AND EXISTS(SELECT 1 FROM message m WHERE m.session_id=?1
              AND m.id=json_extract(job_notification.payload,'$.deferred_delivery_message_id')
              AND m.finalized_seq>?2 AND m.is_squashed=1)",
        params![sid, cutoff],
    )?;
    withdraw_reverted_job_notifications(tx, sid, cutoff, at)
}

/// Undoing a context rewind can put the original recipient back before another real turn.
pub fn restore_deferred_job_deliveries(tx: &Transaction<'_>, sid: &str, at: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE job_notification SET delivered_at=?2,
        payload=json_set(json_remove(payload,'$.deferred_rewind_message_id'),
                         '$.deferred_delivery_message_id',json_extract(payload,'$.deferred_rewind_message_id'))
        WHERE session_id=?1 AND delivered_at IS NULL
          AND EXISTS(SELECT 1 FROM message m WHERE m.session_id=?1 AND m.is_squashed=0
              AND m.id=json_extract(job_notification.payload,'$.deferred_rewind_message_id'))",
        params![sid, at],
    )?;
    Ok(())
}

/// Prevent replay of notifications from turns removed by a committed context rewind.
pub fn withdraw_reverted_job_notifications(
    tx: &Transaction<'_>,
    sid: &str,
    cutoff: u64,
    at: i64,
) -> Result<(), StoreError> {
    tx.execute("UPDATE job SET spec_json=json_set(spec_json,'$.rollback_cancel',json('true')) WHERE session_id=?1 AND parent_run_id IN
        (SELECT run_id FROM event WHERE stream_id=?1 AND type='run.started' AND seq>?2)", params![sid,cutoff])?;
    tx.execute("UPDATE job_notification SET delivered_at=?3,payload=json_set(payload,'$.withdrawn',json('true')) WHERE session_id=?1 AND delivered_at IS NULL AND kind IN ('job.bridge',?4) AND
        json_extract(payload,'$.origin_run_id') IN (SELECT run_id FROM event WHERE stream_id=?1 AND type='run.started' AND seq>?2)", params![sid,cutoff,at,SUBAGENT_MESSAGE_KIND])?;
    withdraw_reverted_subagent_notifications(tx, sid, cutoff, at)
}

fn withdraw_reverted_subagent_notifications(
    tx: &Transaction<'_>,
    sid: &str,
    cutoff: u64,
    at: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE job SET spec_json=json_set(spec_json,'$.rollback_cancel',json('true')),
        state=CASE WHEN state='running' THEN 'cancelled' ELSE state END,updated_at_ms=?3
        WHERE session_id=?1 AND kind='subagent' AND json_extract(spec_json,'$.dispatch_seq')>?2",
        params![sid, cutoff, at],
    )?;
    tx.execute("UPDATE job_notification SET delivered_at=?3,payload=json_set(payload,'$.withdrawn',json('true'))
        WHERE session_id=?1 AND delivered_at IS NULL AND kind='job.subagent' AND json_extract(payload,'$.dispatch_seq')>?2", params![sid,cutoff,at])?;
    Ok(())
}

#[derive(Clone)]
pub struct BackgroundSubagentJob {
    pub id: String,
    pub parent: String,
    pub origin_run: String,
    pub child: String,
    pub call: String,
    pub team: Option<crate::team::TeamCardSpec>,
}

impl BackgroundSubagentJob {
    // Written in the same transaction as the child session so an acknowledged
    // ID always remains resumable, even if no provider request has started yet.
    pub fn insert(&self, tx: &Transaction<'_>, now: i64) -> Result<u64, StoreError> {
        self.insert_with_kind(tx, now, crate::team::TeamKind::default())
    }

    pub fn insert_with_kind(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        kind: crate::team::TeamKind,
    ) -> Result<u64, StoreError> {
        // Check before inserting a running member job: that row itself would
        // make the owner look like it has unprocessed work and mask acceptance.
        if self.team.is_none() && crate::team::resident_phase(tx, &self.child)?.as_deref() == Some("released") {
            return Err(StoreError::InvalidArgument(
                "This resident was released when its lead was accepted or stopped; dispatch a fresh resident".into(),
            ));
        }
        let seq: u64 = tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&self.parent], |r| r.get(0))?;
        // The turn is authoritative even if its metering row has not been projected yet.
        let spec =
            json!({"child_id":self.child,"call_id":self.call,"dispatch_seq":seq,"origin_run_id":self.origin_run});
        tx.execute(
            "INSERT INTO job(id,session_id,parent_run_id,kind,state,spec_json,created_at_ms,updated_at_ms)
                    VALUES (?1,?2,(SELECT id FROM run WHERE id=?3 AND session_id=?2),'subagent','running',?4,?5,?5)",
            (&self.id, &self.parent, &self.origin_run, spec.to_string(), now),
        )?;
        // Session admission has just written the effective selector. Preserve it before another
        // resume updates that mutable row; settings edits must never rewrite an old job's route.
        tx.execute(
            "UPDATE job SET spec_json=json_set(spec_json,'$.tier',s.active_tier,
            '$.provider_id',s.backend_id,'$.model_id',s.model_id,'$.thinking',s.current_thinking)
            FROM session s WHERE job.id=?1 AND s.id=?2",
            (&self.id, &self.child),
        )?;
        if let Some(card) = &self.team {
            crate::team::bind(tx, self, card, kind)?;
        } else {
            crate::team::rebind(tx, self)?;
        }
        Ok(seq)
    }
}

pub fn settle_background_subagent_in_tx(
    tx: &Transaction<'_>,
    job: &BackgroundSubagentJob,
    status: &str,
    mut event: Value,
    mut payload: Value,
    now: i64,
) -> Result<bool, StoreError> {
    let state = match status {
        "succeeded" | "cancelled" => status,
        // It ended its run to wait for an answer.
        "waiting" => "succeeded",
        "interrupted" => "uncertain",
        _ => "failed",
    };
    let mut stmt = tx.prepare("UPDATE job SET state=?2,result_json=json_set(?3,'$.dispatch_seq',json_extract(spec_json,'$.dispatch_seq')),updated_at_ms=?4
        WHERE id=?1 AND state='running' AND NOT COALESCE(json_extract(spec_json,'$.rollback_cancel'),0)
        AND EXISTS(SELECT 1 FROM session WHERE id=?5 AND state<>'deleted')
        RETURNING json_extract(spec_json,'$.dispatch_seq')")?;
    let mut rows = stmt.query((&job.id, state, payload.to_string(), now, &job.parent))?;
    let Some(row) = rows.next()? else { return Ok(false) };
    let dispatch_seq: u64 = row.get(0)?;
    drop(rows);
    drop(stmt);
    crate::team::add_owner_notice(tx, &job.id, &mut payload)?;
    payload["dispatch_seq"] = json!(dispatch_seq);
    enqueue_job_notification_in_tx(
        tx,
        &format!("notif-subagent-{}", job.id),
        &job.parent,
        "job.subagent",
        &payload.to_string(),
        now,
    )?;
    let event_type = if state == "succeeded" { "subagent.completed" } else { "subagent.failed" };
    let display_state = if state == "succeeded" {
        "completed"
    } else if matches!(status, "cancelled" | "interrupted" | "paused") {
        status
    } else {
        "failed"
    };
    event["state"] = json!(display_state);
    event["background"] = json!(true);
    event["child_id"] = json!(job.child);
    event["child_session"] = json!(true);
    append_in_tx(
        tx,
        &NewEvent {
            event_id: &format!("evt_subagent_{}", job.id),
            stream_id: &job.parent,
            kind: event_type,
            at_ms: now,
            operation_id: None,
            run_id: Some(&job.origin_run),
            payload: &event,
        },
    )?;
    crate::metering::project_event_in_tx(tx, &job.parent, event_type, Some(&job.origin_run), &event, now)?;
    Ok(true)
}

impl Store {
    /// Persist a pending job notification; returns false if id already exists.
    pub fn enqueue_job_notification(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        payload: &str,
        created_at: i64,
    ) -> Result<bool, StoreError> {
        let id = id.to_owned();
        let session_id = session_id.to_owned();
        let kind = kind.to_owned();
        let payload = payload.to_owned();
        self.write_with(move |tx, _| enqueue_job_notification_in_tx(tx, &id, &session_id, &kind, &payload, created_at))
    }

    /// List undelivered job notifications ordered by creation timestamp.
    pub fn list_undelivered_job_notifications(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<JobNotificationRecord>, StoreError> {
        let sid = session_id.map(str::to_owned);
        self.read_with(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, kind, payload, created_at, delivered_at
                 FROM job_notification
                 WHERE delivered_at IS NULL AND (?1 IS NULL OR session_id = ?1)
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let rows = stmt.query_map([&sid], notification_record)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)
        })
    }

    /// Snapshot one autonomous subagent batch after retiring superseded results.
    pub fn pending_subagent_notifications(
        &self,
        session_id: &str,
        at_ms: i64,
    ) -> Result<Vec<JobNotificationRecord>, StoreError> {
        let sid = session_id.to_owned();
        self.write_with(move |tx, _| {
            supersede_subagent_notifications(tx, &sid, at_ms)?;
            let mut q = tx.prepare(
                "SELECT id,session_id,kind,payload,created_at,delivered_at
                FROM job_notification WHERE session_id=?1 AND kind='job.subagent' AND delivered_at IS NULL
                  AND NOT COALESCE(json_extract(payload,'$.deferred_until_user'),0)
                ORDER BY created_at,rowid",
            )?;
            let rows = q.query_map([&sid], notification_record)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)
        })
    }

    /// Parked results, plus all pending results while autonomous wakes are paused.
    pub fn deferred_job_notifications(
        &self,
        session_id: &str,
        limit: u32,
        at_ms: i64,
    ) -> Result<Vec<JobNotificationRecord>, StoreError> {
        let sid = session_id.to_owned();
        self.write_with(move |tx, _| {
            supersede_subagent_notifications(tx, &sid, at_ms)?;
            let mut q = tx.prepare(
                "SELECT id,session_id,kind,payload,created_at,delivered_at
                FROM job_notification WHERE session_id=?1 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'
                  AND kind<>'context.auto_handoff'
                  AND (json_extract(payload,'$.deferred_until_user')=1 OR
                       EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||?1))
                ORDER BY created_at,rowid LIMIT ?2",
            )?;
            let rows = q.query_map((&sid, limit), notification_record)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)
        })
    }

    /// Fetch a single job notification record by id.
    pub fn get_job_notification(&self, id: &str) -> Result<Option<JobNotificationRecord>, StoreError> {
        let id = id.to_owned();
        self.read_with(move |conn| {
            conn.query_row(
                "SELECT id, session_id, kind, payload, created_at, delivered_at
                 FROM job_notification
                 WHERE id = ?1",
                [&id],
                notification_record,
            )
            .optional()
            .map_err(StoreError::from)
        })
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrate::apply_migrations(&mut db).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        db
    }

    fn seed(db: &rusqlite::Connection, started: bool) {
        db.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('s','session',1)", []).unwrap();
        db.execute(
            "INSERT INTO job_notification(id,session_id,kind,payload,created_at) VALUES
            ('res','s','quota.resume','{\"quota_account\":\"gpt:new\"}',1),
            ('dc','s','deploy.continue','{}',2)",
            [],
        )
        .unwrap();
        if started {
            db.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                VALUES ('e1','s',1,'run.started',1,3,'r1','{\"input_ids\":[\"jinp_res\"]}')",
                [],
            )
            .unwrap();
        }
    }

    fn allowed(db: &rusqlite::Connection) -> bool {
        job_wake_allowed(db, "s", &["dc".into()], Some(("gpt:new", "chatgpt", "m")), false, 10).unwrap()
    }

    #[test]
    fn pending_resume_blocks_other_wakes_until_consumed() {
        let db = db();
        seed(&db, false);
        assert!(!allowed(&db), "an unconsumed resume still holds other wakes");
    }

    #[test]
    fn resume_that_already_started_a_run_does_not_block_other_wakes() {
        let mut db = db();
        seed(&db, true);
        assert!(allowed(&db), "a resume whose input opened a run is spent");
        let tx = db.transaction().unwrap();
        assert_eq!(settle_consumed_quota_resumes_in_tx(&tx, "s", 20).unwrap(), 1);
        tx.commit().unwrap();
        let at: Option<i64> =
            db.query_row("SELECT delivered_at FROM job_notification WHERE id='res'", [], |r| r.get(0)).unwrap();
        assert_eq!(at, Some(20));
    }
}

#[test]
fn a_failed_wake_rests_longer_each_time_and_then_waits_for_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(crate::StoreConfig::new(dir.path())).unwrap();
    store
        .write_with(|tx, _| {
            let mut rests = Vec::new();
            while let WakePause::Until(at_ms) = next_wake_pause(tx, "s", 1_000)? {
                pause_wakes_in_tx(tx, "s", WakePause::Until(at_ms))?;
                assert_eq!(wake_retry_at(tx, "s")?, Some(at_ms));
                assert!(!end_due_wake_pause_in_tx(tx, "s", at_ms - 1)? && job_wakes_paused(tx, "s")?);
                assert!(end_due_wake_pause_in_tx(tx, "s", at_ms)? && !job_wakes_paused(tx, "s")?);
                rests.push((at_ms - 1_000) / 1_000);
            }
            assert_eq!(rests, WAKE_RETRY_DELAYS_SECS);

            // Neither the user's pause nor the one of the quota ends by itself.
            pause_wakes_in_tx(tx, "s", WakePause::UntilUser)?;
            assert_eq!(wake_retry_at(tx, "s")?, None);
            assert!(!end_due_wake_pause_in_tx(tx, "s", i64::MAX)?);
            meta::set(tx, "job_wake_paused:s", "quota")?;
            assert!(!end_due_wake_pause_in_tx(tx, "s", i64::MAX)? && job_wake_pause_quota_owned(tx, "s")?);

            forget_wake_failures_in_tx(tx, "s")?;
            assert_eq!(next_wake_pause(tx, "s", 0)?, WakePause::Until(30_000));
            Ok(())
        })
        .unwrap();
}
