//! What the keep-alive of a cache asks about quotas.

use super::*;

impl ProviderRegistry {
    /// Do not run usage.get (which requests fresh GPT usage for *every* provider).
    /// Bridge samples and quota resets use Unix wall time, independent of the
    /// scheduler's monotonic TTL clock. Never substitute a weekly limit.
    pub(crate) fn keeper_quota(&self, req: &PreparedRequest) -> Option<f64> {
        let account = current_account(self, req.provider_id.as_str(), &req.model_id)?;
        cached_windows_for(self, &account, auth::now_ms(), QuotaUse::Keeper)
            .into_iter()
            .find(|w| w.period == Period::FiveHour)
            .map(|w| w.used)
    }

    /// Read-only hint for an already rejected keeper probe, never schedules a wake.
    /// A proactive wrap (not yet rejected) or a sibling route's wait is not a hard limit.
    pub(crate) fn keeper_reported_reset_at_ms(
        &self,
        sid: &str,
        parent: Option<&str>,
        provider: &str,
        model: &str,
        now: i64,
    ) -> Option<i64> {
        let account = current_account(self, provider, model)?;
        let rejected_wait = self.store().and_then(|store| {
            store
                .read_with(|c| {
                    Ok(c.query_row(
                        "SELECT MAX(reset_at_ms) FROM quota_wait
                 WHERE (session_id=?1 OR session_id=?2) AND account=?3
                   AND provider_id=?4 AND model_id=?5 AND rejected=1 AND reset_at_ms>?6",
                        (sid, parent, &account, provider, model, now),
                        |r| r.get::<_, Option<i64>>(0),
                    )?)
                })
                .ok()
                .flatten()
        });
        cached_windows_for(self, &account, now, QuotaUse::Keeper)
            .into_iter()
            .filter(|w| w.used >= 100.0)
            .map(|w| w.reset)
            .chain(rejected_wait)
            .max()
    }

    /// Earliest pending quota wake (reset + resume delay) for a session, if any.
    pub(crate) fn quota_wake_at_ms(&self, sid: &str) -> Option<i64> {
        let store = self.store()?;
        store
            .read_with(|c| {
                Ok(c.query_row("SELECT MIN(reset_at_ms) FROM quota_wait WHERE session_id=?1", [sid], |r| {
                    r.get::<_, Option<i64>>(0)
                })?)
            })
            .ok()
            .flatten()
            .map(|reset| reset.saturating_add(RESUME_SAFETY_MS))
    }

    /// 子代理保活要等到的唤醒时间：父会话在同一账号上的等待，或子代理自己收到过的收尾记录。
    /// Wake a child's keeper waits for: the parent's wait on the same account, or the child's own wrap record.
    pub(crate) fn child_quota_wake_at_ms(&self, child: &str, parent: &str, provider: &str, model: &str) -> Option<i64> {
        let account = current_account(self, provider, model)?;
        let store = self.store()?;
        if team::is_member(&store, child).ok()? {
            let now = self.clock.now_ms();
            let reset = team::wait_at(&store, child, &account).ok().flatten()?;
            if cached_windows(self, &account, now)
                .iter()
                .any(|window| window.period == Period::Week && window.reset == reset)
            {
                return None;
            }
            return Some(reset.saturating_add(RESUME_SAFETY_MS)).filter(|wake| *wake >= now);
        }
        let floor = self.clock.now_ms().saturating_sub(RESUME_SAFETY_MS + CHILD_HOLD_GRACE_MS);
        store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT MAX(reset_at_ms) FROM (
                SELECT reset_at_ms FROM quota_wait WHERE session_id=?1 AND account=?3
                UNION ALL SELECT reset_at_ms FROM quota_notice WHERE session_id=?2 AND account=?3
                    AND window IN ('five_hour','five_hour_missed') AND reset_at_ms>=?4)",
                    (parent, child, &account, floor),
                    |r| r.get::<_, Option<i64>>(0),
                )?)
            })
            .ok()
            .flatten()
            .map(|reset| reset.saturating_add(RESUME_SAFETY_MS))
    }
}
