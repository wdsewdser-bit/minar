//! A provider refused a turn because the quota is used up, or accepts turns again.

use super::*;

/// Called only for the terminal provider failure of an actual session turn, never for an isolated probe.
fn rejected_at_key(account: &str, provider: &str, model: &str) -> String {
    format!("quota_rejected_at:{}", json!([account, provider, model]))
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
        let mut q = c.prepare("SELECT backend_id,model_id,started_at_ms FROM run WHERE id=?1 AND session_id=?2
            AND (EXISTS(SELECT 1 FROM quota_wait WHERE rejected=1) OR EXISTS(SELECT 1 FROM meta WHERE key GLOB 'quota_backoff:*'))")?;
        let mut rows = q.query((run, sid))?;
        Ok(if let Some(r) = rows.next()? { Some((r.get(0)?, r.get(1)?, r.get(2)?)) } else { None })
    })?;
    let Some((provider, model, started)) = found else {
        return Ok(());
    };
    let Some(account) = persistent::run_account(registry, run).or_else(|| current_account(registry, &provider, &model))
    else {
        return Ok(());
    };
    let (sid, now) = (sid.to_owned(), auth::now_ms());
    Ok(store.write_with(move |tx, _| {
        let stale: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1 AND CAST(value_json AS INTEGER)>=?2)",
            (rejected_at_key(&account, &provider, &model), started),
            |r| r.get(0),
        )?;
        if stale {
            return Ok(());
        }
        tx.execute("DELETE FROM meta WHERE key=?1", [format!("quota_backoff:{}", json!([account, provider, model]))])?;
        tx.execute(
            "UPDATE quota_wait SET rejected=0 WHERE session_id=?1 AND account=?2 AND provider_id=?3 AND model_id=?4",
            (&sid, &account, &provider, &model),
        )?;
        tx.execute(
            "UPDATE quota_wait SET reset_at_ms=?4 WHERE account=?1 AND provider_id=?2 AND model_id=?3
            AND rejected=1 AND reset_at_ms>?4",
            (&account, &provider, &model, now.saturating_sub(RESUME_SAFETY_MS)),
        )?;
        Ok(())
    })?)
}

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
    if !store.read_with(|c| Ok(c.query_row(ENABLED, [], |r| r.get::<_, bool>(0))?))? {
        return Ok(false);
    }
    let route: Option<(String, String)> = store.read_with(|c| {
        let mut q = c.prepare("SELECT backend_id,model_id FROM run WHERE id=?1 AND session_id=?2")?;
        let mut rows = q.query((run, sid))?;
        Ok(if let Some(r) = rows.next()? { Some((r.get(0)?, r.get(1)?)) } else { None })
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
    let sid = sid.to_owned();
    let run = run.to_owned();
    Ok(store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? { return Ok(false); }
        let key = format!("quota_backoff:{}", json!([account,provider,model]));
        let reset = if let Some(reset) = reset {
            tx.execute("DELETE FROM meta WHERE key=?1", [&key])?;
            reset
        } else {
            // Same route, same cooling period: concurrent sessions share a single attempt.
            let (attempt, until): (u8, i64) = tx.query_row(
                "SELECT COALESCE(MAX(json_extract(value_json,'$.attempt')),0), COALESCE(MAX(json_extract(value_json,'$.until')),0) FROM meta WHERE key=?1",
                [&key], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if until > now { until } else {
                let attempt = attempt.saturating_add(1);
                let until = now.saturating_add(harness_providers::quota_backoff_ms(attempt));
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                    (&key, json!({"attempt":attempt,"until":until}).to_string()))?;
                until
            }
        };
        tx.execute(WAIT, (&sid,&account,&provider,&model,reset,true))?;
        // A typed quota rejection after a failed-wake pause means quota (not the earlier provider
        // fault) is what blocks the session now: hand the pause to quota recovery. The pause stays
        // (job notifications remain held); only quota READY/due checks stop honouring it.
        tx.execute("UPDATE meta SET value_json='\"quota\"' WHERE key=?1", [format!("job_wake_paused:{sid}")])?;
        if confirmed {
            tx.execute("INSERT INTO meta(key,value_json)
                SELECT ?1,json_object('run',?2,'account',?3,'reset',reset_at_ms) FROM quota_wait
                WHERE session_id=?4 AND account=?3 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                (persistent::rejection_key(&sid), run, &account, &sid))?;
        }
        tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
            (rejected_at_key(&account, &provider, &model), now.to_string()))?;
        // Team recovery already consumed the members' waits. Keep their
        // branch IDs with the superseded receipt; the receiving route's new
        // wait will carry them forward even when the trigger account differed.
        tx.execute("UPDATE job_notification
            SET delivered_at=?3,payload=json_set(payload,'$.team_retry_account',?2)
            WHERE session_id=?1 AND kind='quota.resume' AND delivered_at IS NULL
            AND json_type(payload,'$.team_branches')='object'", (&sid,&account,now))?;
        // If an earlier wake was already queued, the new provider reset supersedes it.
        tx.execute("UPDATE job_notification SET delivered_at=?3 WHERE session_id=?1 AND delivered_at IS NULL
            AND kind='quota.resume' AND json_extract(payload,'$.quota_account')=?2", (sid,account,now))?;
        Ok(true)
    })?)
}
