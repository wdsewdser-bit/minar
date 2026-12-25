//! A provider refused a turn because the quota is used up, or accepts turns again.

use super::*;
use harness_store::{meta, StoreError};
use rusqlite::{OptionalExtension, Transaction};

/// The route of a refused turn: the limits of two models of one account can differ.
struct Route {
    account: QuotaAccount,
    provider: String,
    model: String,
}

impl Route {
    fn rejected_at_key(&self) -> String {
        format!("quota_rejected_at:{}", json!([self.account, self.provider, self.model]))
    }

    fn backoff_key(&self) -> String {
        format!("quota_backoff:{}", json!([self.account, self.provider, self.model]))
    }
}

/// A run that started after the latest rejection and succeeded proves this route has quota again.
/// Its own scheduled wake stays; peers held on the same route become due now and get their one merged wake.
pub(in crate::runtime_bridge) fn recover_after_success(
    registry: &ProviderRegistry,
    store: &Store,
    sid: &str,
    run: &str,
) -> Result<()> {
    let found: Option<(String, String, i64)> = store.read_with(|c| {
        Ok(c.query_row(
            "SELECT backend_id,model_id,started_at_ms FROM run WHERE id=?1 AND session_id=?2
            AND (EXISTS(SELECT 1 FROM quota_wait WHERE rejected=1)
                OR EXISTS(SELECT 1 FROM meta WHERE key GLOB 'quota_backoff:*'))",
            (run, sid),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
    })?;
    let Some((provider, model, started)) = found else {
        return Ok(());
    };
    let Some(account) = persistent::run_account(registry, run).or_else(|| current_account(registry, &provider, &model))
    else {
        return Ok(());
    };
    let route = Route { account, provider, model };
    let (sid, now) = (sid.to_owned(), auth::now_ms());
    Ok(store.write_with(move |tx, _| {
        if meta::get::<i64>(tx, &route.rejected_at_key())?.is_some_and(|at| at >= started) {
            return Ok(());
        }
        meta::delete(tx, &route.backoff_key())?;
        let Route { account, provider, model } = &route;
        tx.execute(
            "UPDATE quota_wait SET rejected=0 WHERE session_id=?1 AND account=?2 AND provider_id=?3 AND model_id=?4",
            (&sid, account, provider, model),
        )?;
        tx.execute(
            "UPDATE quota_wait SET reset_at_ms=?4 WHERE account=?1 AND provider_id=?2 AND model_id=?3
            AND rejected=1 AND reset_at_ms>?4",
            (account, provider, model, now.saturating_sub(RESUME_SAFETY_MS)),
        )?;
        Ok(())
    })?)
}

/// Records the wait of a session whose turn was refused, and returns whether a wake is scheduled.
/// Called only for the last provider failure of a real turn, never for an isolated probe.
pub(in crate::runtime_bridge) fn schedule_rejection(
    registry: &ProviderRegistry,
    sid: &str,
    run: &str,
    error: &ProviderError,
) -> Result<bool> {
    let ProviderError::RateLimited { message, retry_after_ms } = error else {
        return Ok(false);
    };
    let Some(store) = registry.store() else {
        return Ok(false);
    };
    let route: Option<(String, String)> = store.read_with(|c| {
        if !enabled(c)? {
            return Ok(None);
        }
        let sql = "SELECT backend_id,model_id FROM run WHERE id=?1 AND session_id=?2";
        Ok(c.query_row(sql, (run, sid), |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    })?;
    let Some((provider, model)) = route else {
        return Ok(false);
    };
    let pinned = persistent::run_account(registry, run);
    let confirmed = pinned.is_some()
        && message
            .find('{')
            .and_then(|at| serde_json::from_str::<Value>(&message[at..]).ok())
            .is_some_and(|body| body["quota_exhausted"] == true);
    let Some(account) = pinned.or_else(|| current_account(registry, &provider, &model)) else {
        return Ok(false);
    };
    let now = auth::now_ms();
    let reset = harness_providers::quota_reset_from_message(message, now)
        .or_else(|| {
            cached_windows(registry, &account, now).into_iter().filter(|w| w.used >= 100.0).map(|w| w.reset).max()
        })
        .or_else(|| now.checked_add(i64::try_from((*retry_after_ms)?).ok()?))
        .filter(|reset| *reset > now);
    if reset.is_none() && !confirmed {
        return Ok(false);
    }
    let route = Route { account, provider, model };
    let (sid, run) = (sid.to_owned(), run.to_owned());
    Ok(store.write_with(move |tx, _| {
        if !enabled(tx)? {
            return Ok(false);
        }
        let reset = if let Some(reset) = reset {
            meta::delete(tx, &route.backoff_key())?;
            reset
        } else {
            next_attempt_at(tx, &route.backoff_key(), now)?
        };
        tx.execute(WAIT, (&sid, &route.account, &route.provider, &route.model, reset, true))?;
        // A typed quota rejection after a failed-wake pause means quota (not the earlier provider
        // fault) is what blocks the session now: hand the pause to quota recovery. The pause stays
        // (job notifications remain held); only quota READY/due checks stop honouring it.
        tx.execute("UPDATE meta SET value_json='\"quota\"' WHERE key=?1", [format!("job_wake_paused:{sid}")])?;
        if confirmed {
            tx.execute(
                "INSERT INTO meta(key,value_json)
                SELECT ?1,json_object('run',?2,'account',?3,'reset',reset_at_ms) FROM quota_wait
                WHERE session_id=?4 AND account=?3 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                (persistent::rejection_key(&sid), run, &route.account, &sid),
            )?;
        }
        meta::set(tx, &route.rejected_at_key(), &now)?;
        supersede_wakes(tx, &sid, &route.account, now)?;
        Ok(true)
    })?)
}

/// How often a provider without a known reset was tried again, and until when all sessions wait.
#[derive(Default, serde::Deserialize, serde::Serialize)]
struct Backoff {
    attempt: u8,
    until: i64,
}

/// The provider named no reset. Sessions on the same route share one attempt per cooling period.
fn next_attempt_at(tx: &Transaction<'_>, key: &str, now: i64) -> std::result::Result<i64, StoreError> {
    let last: Backoff = meta::get(tx, key)?.unwrap_or_default();
    if last.until > now {
        return Ok(last.until);
    }
    let attempt = last.attempt.saturating_add(1);
    let until = now.saturating_add(harness_providers::quota_backoff_ms(attempt));
    meta::set(tx, key, &Backoff { attempt, until })?;
    Ok(until)
}

/// A wake that was already queued for this account is void: the new wait replaces it.
fn supersede_wakes(tx: &Transaction<'_>, sid: &str, account: &QuotaAccount, now: i64) -> rusqlite::Result<()> {
    // Team recovery already consumed the members' waits. Keep their
    // branch IDs with the superseded receipt; the receiving route's new
    // wait will carry them forward even when the trigger account differed.
    tx.execute(
        "UPDATE job_notification SET delivered_at=?3,payload=json_set(payload,'$.team_retry_account',?2)
        WHERE session_id=?1 AND kind='quota.resume' AND delivered_at IS NULL
        AND json_type(payload,'$.team_branches')='object'",
        (sid, account, now),
    )?;
    tx.execute(
        "UPDATE job_notification SET delivered_at=?3 WHERE session_id=?1 AND delivered_at IS NULL
        AND kind='quota.resume' AND json_extract(payload,'$.quota_account')=?2",
        (sid, account, now),
    )?;
    Ok(())
}
