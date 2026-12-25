//! The recorded waits for a reset, and the wake that ends one.

use super::*;
use harness_store::StoreError;
use rusqlite::Connection;

/// A wait stays out of job_notification until it is due: an ordinary user turn and the recovery after a restart
/// must not deliver a future wake early.
pub(super) const WAIT: &str = "INSERT INTO quota_wait(session_id,account,provider_id,model_id,reset_at_ms,rejected)
    VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id,account) DO UPDATE SET
        provider_id=excluded.provider_id, model_id=excluded.model_id,
        reset_at_ms=MAX(quota_wait.reset_at_ms,excluded.reset_at_ms),
        rejected=MAX(quota_wait.rejected,excluded.rejected)";

pub(super) const RESUME: &str = "The quota is back. Read the ledger and go on: compare the ledger or the handoff document with the state of the work, then continue at the step where you stopped. Do not repeat work that is verified.";

/// Records that a session is woken after `reset`, although it was not asked to stop.
pub(super) fn record_wait(store: &Store, target: &Target, reset: i64) -> Result<()> {
    let known: bool = store.read_with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM quota_wait WHERE session_id=?1 AND account=?2
                AND provider_id=?3 AND model_id=?4 AND reset_at_ms>=?5)",
            (&target.sid, &target.account, &target.provider, &target.model, reset),
            |r| r.get(0),
        )?)
    })?;
    if known {
        return Ok(());
    }
    let target = target.clone();
    Ok(store.write_with(move |tx, _| {
        tx.execute(WAIT, (&target.sid, &target.account, &target.provider, &target.model, reset, false))?;
        Ok(())
    })?)
}

/// Sessions with queued results on the same rejected account need their own durable resume.
pub(in crate::runtime_bridge) fn hold_shared_job_wake(
    store: &Store,
    sid: &str,
    account: &str,
    provider: &str,
    model: &str,
) -> Result<bool> {
    let now = auth::now_ms();
    const PEER_RESET: &str = "SELECT MAX(reset_at_ms) FROM quota_wait
        WHERE account=?1 AND provider_id=?4 AND model_id=?5 AND rejected=1 AND reset_at_ms>?2 AND session_id<>?3
          AND COALESCE((SELECT json_extract(value_json,'$.enabled') FROM meta WHERE key='quota_automation_settings'),1)";
    let reset: Option<i64> =
        store.read_with(|c| Ok(c.query_row(PEER_RESET, (account, now, sid, provider, model), |r| r.get(0))?))?;
    if reset.is_none() {
        return Ok(false);
    }
    let (sid, account, provider, model) = (sid.to_owned(), account.to_owned(), provider.to_owned(), model.to_owned());
    Ok(store.write_with(move |tx, _| {
        let reset: Option<i64> = tx.query_row(PEER_RESET, (&account, now, &sid, &provider, &model), |r| r.get(0))?;
        let Some(reset) = reset else {
            return Ok(false);
        };
        tx.execute(WAIT, (sid, account, provider, model, reset, true))?;
        Ok(true)
    })?)
}

/// A quota warning is not proof that work was paused. Match the original
/// account, provider, model and live wait before accepting a wrap receipt.
pub(in crate::runtime_bridge) fn quota_pause_confirmed(
    registry: &ProviderRegistry,
    sid: &str,
    run: &str,
    target: &harness_runtime::ResolvedModelTarget,
    wrap: Option<&Value>,
) -> Result<bool> {
    let Some(store) = registry.store() else { return Ok(false) };
    let (provider, model) = (target.provider_id.as_str(), target.model_id.as_str());
    let Some(account) = current_account(registry, provider, model) else { return Ok(false) };
    // An in-flight Persistent run is pinned. Pool eligibility alone is not
    // evidence that a new account has successfully taken over its boundary.
    let persistent = target.thinking == ThinkingLevel::Persistent
        && provider == "chatgpt"
        && model == harness_providers::chatgpt::persistent::MODEL;
    if !persistent && has_quota_alternate(registry, provider, &account) {
        return Ok(false);
    }
    let now = registry.clock.now_ms();
    Ok(store.read_with(|db| {
        let reset: Option<i64> = db.query_row(
            "SELECT MAX(reset_at_ms) FROM quota_wait WHERE session_id=?1 AND account=?2
                AND provider_id=?3 AND model_id=?4 AND rejected=0 AND reset_at_ms>?5",
            (sid, &account, provider, model, now),
            |row| row.get(0),
        )?;
        let Some(reset) = reset else { return Ok(false) };
        if !enabled(db)? {
            return Ok(false);
        }
        if let Some(notice) = wrap {
            return Ok(notice_kind(notice) == Some("quota.wrap")
                && notice["reset_at_ms"] == reset
                && QuotaAccount::of_notice(notice).as_ref() == Some(&account)
                && notice["provider_id"] == provider
                && notice["model_id"] == model);
        }
        // Ultra delivers an inbox fact in the current run, not a new wrap
        // turn. Only the owner's own five-hour receipt, acknowledged by this
        // run, counts. Never treat a descendant's notice as a root pause.
        let target = Target { sid: sid.into(), account, provider: provider.into(), model: model.into() };
        let (id, _) = notification(&target, "quota.wrap", reset, "");
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM event e JOIN team_owner_cursor c ON c.owner=e.stream_id
                WHERE e.event_id=?1 AND e.stream_id=?2 AND e.type='provider.warning'
                AND json_extract(e.payload_json,'$.wrap_run')=?3
                AND json_extract(e.payload_json,'$.wrap_fact')<=c.through_seq)",
            (format!("evt_{id}"), sid, run),
            |row| row.get(0),
        )?)
    })?)
}

/// The names of the subagents that wrapped up before this reset.
/// On the team path, cards already follow their own wait and completion rules, so `ordinary_only` omits them.
pub(super) fn paused_subagents(
    c: &Connection,
    target: &Target,
    reset: i64,
    ordinary_only: bool,
) -> rusqlite::Result<Vec<String>> {
    let mut q = c.prepare(
        "SELECT COALESCE(json_extract(s.settings_json,'$.subagent_name'),s.id) FROM session s
         JOIN quota_notice n ON n.session_id=s.id WHERE s.parent_session_id=?1 AND n.account=?2
         AND n.window IN ('five_hour','five_hour_missed') AND n.reset_at_ms BETWEEN ?3 AND ?4 AND s.state<>'deleted'
         AND (NOT ?5 OR NOT EXISTS(SELECT 1 FROM team_card WHERE child=s.id))
         ORDER BY s.created_at_ms",
    )?;
    let (from, to) = (reset.saturating_sub(3_600_000), reset.saturating_add(600_000));
    let rows = q.query_map((&target.sid, &target.account, from, to, ordinary_only), |r| r.get(0))?;
    rows.collect()
}

const RESUME_THEM: &str = "Check their reports. Resume each one that still has open points with `resume` of the subagent tool; the finished ones need nothing.";

pub(super) fn append_paused_subagents(summary: &mut String, paused: &[String]) {
    if !paused.is_empty() {
        let names = paused.join(", ");
        summary.push_str(&format!("\nThese subagents wrapped up for the quota: {names}. {RESUME_THEM}"));
    }
}

/// Wake text. When the session itself runs on another provider, only its subagents were paused:
/// say so, instead of the generic "read the ledger" that reads as if the main session had stopped.
pub(super) fn resume_summary(own_route: bool, paused: &[String]) -> String {
    if !own_route && !paused.is_empty() {
        let names = paused.join(", ");
        return format!("The subagents {names} wrapped up because their quota ran out, and it is back now. This session itself did not stop: go on with your work. {RESUME_THEM}");
    }
    let mut summary = RESUME.to_owned();
    append_paused_subagents(&mut summary, paused);
    summary
}

pub(super) fn release_due(store: &Store, target: &Target, reset: i64, now: i64) -> Result<()> {
    let (paused, own_route) = store.read_with(|c| {
        let backend: Option<String> =
            c.query_row("SELECT backend_id FROM session WHERE id=?1", [&target.sid], |r| r.get(0)).ok();
        Ok((paused_subagents(c, target, reset, false)?, backend.is_none_or(|b| b == target.provider)))
    })?;
    let (id, payload) = notification(target, "quota.resume", reset, &resume_summary(own_route, &paused));
    let target = target.clone();
    Ok(store.write_with(move |tx, _| {
        if !enabled(tx)? || harness_store::job_notifications::job_wakes_paused_for_quota(tx, &target.sid)? {
            return Ok(());
        }
        let taken = tx.execute(
            "DELETE FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms=?3
            AND EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))",
            (&target.sid, &target.account, reset),
        )?;
        if taken > 0 {
            let payload = payload.to_string();
            harness_store::enqueue_job_notification_in_tx(tx, &id, &target.sid, "quota.resume", &payload, now)?;
        }
        Ok(())
    })?)
}

/// The waits whose reset has passed, except those of a session whose wakes the user paused.
fn due_waits(c: &Connection, now: i64) -> std::result::Result<Vec<(Target, i64)>, StoreError> {
    let mut q = c.prepare(
        "SELECT w.session_id,w.account,w.provider_id,w.model_id,w.reset_at_ms
        FROM quota_wait w JOIN session s ON s.id=w.session_id WHERE w.reset_at_ms<=?1
        AND s.state IN ('idle','running')
        AND (EXISTS(SELECT 1 FROM team_card WHERE child=w.session_id)
            OR NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||w.session_id AND value_json<>json_quote('quota')))",
    )?;
    let mut rows = q.query([now.saturating_sub(RESUME_SAFETY_MS)])?;
    let mut due = Vec::new();
    while let Some(r) = rows.next()? {
        // No request can spend an account that this version does not know.
        let Ok(account) = r.get::<_, String>(1)?.parse() else { continue };
        due.push((Target { sid: r.get(0)?, account, provider: r.get(2)?, model: r.get(3)? }, r.get(4)?));
    }
    Ok(due)
}

impl RuntimeService {
    /// Turns the waits whose reset has passed into wakes and starts the sessions that have a notice to read.
    pub(super) fn quota_deliver_due(&self, now: i64) -> Result<()> {
        let mut due = self.store.read_with(|c| due_waits(c, now))?;
        // An unadmitted handoff may have lost its target on restart or a
        // manual switch. At the original reset, retire that reservation and
        // release the intact wait through the ordinary resume path exactly once.
        for (target, reset) in &due {
            if target.provider == "chatgpt" && target.model == harness_providers::chatgpt::persistent::MODEL {
                persistent::expire_reservation(&self.store, target, *reset, now)?;
            }
        }
        // The wait keeps the account it was recorded for, but any account of the ChatGPT pool can end it.
        due.retain(|(target, _)| {
            if is_chatgpt_route(&self.registry, &target.provider, &target.account) {
                self.registry.chatgpt.has_available_account()
            } else {
                current_account(&self.registry, &target.provider, &target.model).as_ref() == Some(&target.account)
            }
        });
        team::release(&self.store, due, now)?;
        for sid in self.sessions_with_quota_notices(now)? {
            // An automatic wake must not rebuild an exited actor, or a lasting fault would start turn after turn.
            if self.actor_exited(&sid) {
                continue;
            }
            if let Err(error) = self.ensure_session(&sid) {
                eprintln!("could not wake quota notification for {sid}: {error}");
                continue;
            }
            if let Some(st) = self.sessions.lock().expect("sessions").get(&sid) {
                st.session_tool_runner.jobs.wake_notifications();
                // The idle wake only fires between turns; a notice to wrap up must reach a long turn.
                st._job_notifications.wake_urgent();
            }
        }
        Ok(())
    }

    fn sessions_with_quota_notices(&self, now: i64) -> Result<BTreeSet<String>> {
        let pending: Vec<(String, String, String, bool)> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT n.session_id,n.payload,n.id,
                NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||n.session_id AND value_json<>json_quote('quota'))
                AND NOT EXISTS(SELECT 1 FROM quota_wait w WHERE w.session_id=n.session_id AND w.rejected=1
                    AND w.account=json_extract(n.payload,'$.quota_account'))
                FROM job_notification n JOIN session s ON s.id=n.session_id
                WHERE n.delivered_at IS NULL AND n.kind IN ('quota.wrap','quota.handoff','quota.resume')
                AND s.state IN ('idle','running')",
            )?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        let mut sessions = BTreeSet::new();
        for (sid, payload, id, can_wake) in pending {
            let Ok(payload) = serde_json::from_str(&payload) else {
                continue;
            };
            // Cleanup is not a wake: the old account may already have a rejected wait,
            // and the worker may still be waiting on its previously admitted notice.
            if stale_chatgpt_wrap(&self.registry, &payload) {
                job_notifications::dismiss_rotated_quota_wrap(&self.dispatcher, &sid, &id, now)?;
            } else if can_wake && route_matches(&self.registry, &payload) {
                sessions.insert(sid);
            }
        }
        Ok(sessions)
    }
}
