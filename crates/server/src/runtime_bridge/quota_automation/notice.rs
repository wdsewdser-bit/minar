//! The notice of a window that is nearly used up: its texts, its receipt and the record of it.

use super::*;
use harness_store::{
    event_log::{append_in_tx, NewEvent},
    StoreError,
};
use rusqlite::{Connection, Transaction};

pub(super) const CHILD_WRAP: &str = "Wrap up now. Finish only the step you are in. Commit unfinished changes; if they are not ready for a commit, write down in the ledger what you changed and where. Then end this turn with your final report: what is done and verified, what is open, and the next step. Do not start new work. After the reset the main session is woken, and it resumes you for the rest.";

impl Period {
    pub(super) fn notice(self) -> &'static str {
        match self {
            Self::Week => "quota.handoff",
            Self::FiveHour => "quota.wrap",
        }
    }

    fn instructions(self) -> &'static str {
        match self {
            Self::Week => "Update the ledger or the handoff document now. If there is neither, create HANDOFF.md in the working directory. Write down the goal and what you are authorised to do, the results that are done and verified, the current state, the next step, the important files and the commands that verify the work, so that a new session can take over without any other context. Then tell the user the path of the document, go on with the work at hand, and update the document at the end of each phase.",
            Self::FiveHour => "Finish only the step you are in, save your progress and update the ledger. Without a ledger, write a handoff note with the verified results, the open points and the next step. Do not start another task and do not dispatch another subagent. Stop at a point from which the work can be resumed, and wait for the reset. Running subagents get their own notice to wrap up. You are woken after the reset; resume them then.",
        }
    }
}

/// What a model reads about a window that is nearly used up.
pub(super) fn quota_text(window: Window, now: i64, instructions: &str) -> String {
    let Window { period, used, reset } = window;
    let minutes = reset.saturating_sub(now).saturating_add(59_999) / 60_000;
    let name = period.name();
    format!(
        "[Harness] Quota notice: the {name} is {used:.1}% used and resets in about {minutes} minutes. {instructions}"
    )
}

/// The id and the payload of a notice to the session of `target`. One period of a window has one id.
pub(super) fn notification(target: &Target, kind: &str, reset: i64, summary: &str) -> (String, Value) {
    let key = json!([target.sid, target.account, reset]).to_string();
    let id = format!("{kind}:{}", blake3::hash(key.as_bytes()).to_hex());
    let payload = json!({"job_id":id,"job_kind":kind,"status":"ready","summary":summary,
        "quota_account":target.account,"provider_id":target.provider,"model_id":target.model,"reset_at_ms":reset});
    (id, payload)
}

pub(super) fn notice_kind(payload: &Value) -> Option<&str> {
    payload["kind"].as_str().or_else(|| payload["job_kind"].as_str())
}

/// A `provider.warning` about a window that is nearly used up.
pub(super) fn warning_payload(
    code: &str,
    provider: &str,
    account: &QuotaAccount,
    window: Window,
    message: &str,
) -> Value {
    json!({
        "code": code, "provider_id": provider, "quota_bucket_id": account.usage_bucket(), "message": message,
        "window": window.period.id(), "used_percent": window.used, "reset_at_ms": window.reset,
    })
}

/// The warning that a quota is nearly used up. `message` starts with the reading.
pub(super) fn high_warning(target: &Target, window: Window, message: &str) -> Value {
    warning_payload("QUOTA_HIGH", &target.provider, &target.account, window, &format!("Subscription: {message}."))
}

pub(super) fn append_warning(
    tx: &Transaction<'_>,
    sid: &str,
    event_id: &str,
    now: i64,
    payload: &Value,
) -> std::result::Result<(), StoreError> {
    append_in_tx(
        tx,
        &NewEvent {
            event_id,
            stream_id: sid,
            kind: "provider.warning",
            at_ms: now,
            operation_id: None,
            run_id: None,
            payload,
        },
    )?;
    Ok(())
}

/// Whether the session has the notice of the current period.
///
/// The tick asks every few seconds while a quota is high. Only a new notice may open a write transaction.
pub(super) fn announced(
    c: &Connection,
    sid: &str,
    account: &QuotaAccount,
    period: Period,
    now: i64,
) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM quota_notice WHERE session_id=?1 AND account=?2 AND window=?3 AND reset_at_ms>?4)",
        (sid, account, period.id(), now),
        |r| r.get(0),
    )
}

/// Claims the one notice of this window that a session gets per period.
/// A reset that moved while the period lasts does not make a second notice.
pub(super) fn claim_notice(
    tx: &Transaction<'_>,
    sid: &str,
    account: &QuotaAccount,
    window: &str,
    reset: i64,
    now: i64,
) -> rusqlite::Result<bool> {
    let changed = tx.execute(
        "INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
         SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
         ON CONFLICT(session_id,account,window) DO UPDATE SET reset_at_ms=excluded.reset_at_ms
         WHERE quota_notice.reset_at_ms<=?5",
        (sid, account, window, reset, now),
    )?;
    Ok(changed > 0)
}

/// Tells only the user: another account takes over, so the session does not have to stop.
///
/// This is not a receipt of a pause. It must not count as a paused child or hide a later notice to wrap up.
pub(super) fn warn_about_pool(runtime: &RuntimeService, target: &Target, window: Window, now: i64) -> Result<()> {
    let (id, _) = notification(target, "quota.pool_warning", window.reset, "");
    let (sid, event_id) = (target.sid.clone(), format!("evt_{id}"));
    if runtime.store.read_with(|c| Ok(has_event(c, &event_id)?))? {
        return Ok(());
    }
    let warning =
        high_warning(target, window, &format!("{}; another account is ready, the work goes on", window.reading()));
    runtime.dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            if enabled(tx)? && !has_event(tx, &event_id)? {
                append_warning(tx, &sid, &event_id, now, &warning)?;
            }
            Ok(())
        })?)
    })
}

fn has_event(c: &Connection, id: &str) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE event_id=?1)", [id], |r| r.get(0))
}

/// Tells a session once per period to write a handoff (week) or to wrap up (five hours).
/// With `switch` it goes on with another account right after the step it is in.
pub(super) fn record_notice(
    runtime: &RuntimeService,
    target: &Target,
    window: Window,
    now: i64,
    switch: bool,
) -> Result<()> {
    let Window { period, reset, .. } = window;
    if runtime.store.read_with(|c| Ok(announced(c, &target.sid, &target.account, period, now)?))? {
        return Ok(());
    }
    let plan = match period {
        _ if switch => "the current step is finished, then the work goes on with another account",
        Period::FiveHour => "the work wraps up now and wakes by itself after the reset",
        Period::Week => "a handoff document is written",
    };
    let warning = high_warning(target, window, &format!("{}; {plan}", window.reading()));
    let text =
        if switch { persistent::SWITCH_NOTICE.to_owned() } else { quota_text(window, now, period.instructions()) };
    let (id, payload) = notification(target, period.notice(), reset, &text);
    let target = target.clone();
    runtime.dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            let five_hour = period == Period::FiveHour;
            // A reading that is still high must not replace an earlier recovery that has come due.
            if !enabled(tx)?
                || (five_hour && recovery_is_due(tx, &target, now)?)
                || !claim_notice(tx, &target.sid, &target.account, period.id(), reset, now)?
            {
                return Ok(());
            }
            append_warning(tx, &target.sid, &format!("evt_{id}"), now, &warning)?;
            let payload = payload.to_string();
            harness_store::enqueue_job_notification_in_tx(tx, &id, &target.sid, period.notice(), &payload, now)?;
            if five_hour {
                tx.execute(WAIT, (&target.sid, &target.account, &target.provider, &target.model, reset, false))?;
            }
            Ok(())
        })?)
    })
}

fn recovery_is_due(tx: &Transaction<'_>, target: &Target, now: i64) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms<=?3)
            OR EXISTS(SELECT 1 FROM job_notification WHERE session_id=?1 AND kind='quota.resume'
                AND delivered_at IS NULL AND json_extract(payload,'$.quota_account')=?2)",
        (&target.sid, &target.account, now),
        |r| r.get(0),
    )
}
