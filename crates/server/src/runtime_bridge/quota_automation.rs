//! Account-scoped quota policy. A due recovery becomes an ordinary durable actor notification.
use super::*;
use harness_store::meta;

mod accounts;
pub(super) mod child;
mod keeper;
mod notice;
pub(super) mod persistent;
mod readings;
mod rejection;
pub(super) mod team;
#[cfg(test)]
mod tests;
mod wake;

use accounts::{claude_account, gpt_account, is_agy_route, is_chatgpt_route};
pub(super) use accounts::{
    current_account, has_quota_alternate, notification_session_route, route_matches, stale_chatgpt_wrap, QuotaAccount,
};
use notice::{
    announced, append_warning, claim_notice, high_warning, notice_kind, notification, quota_text, record_notice,
    warn_about_pool, warning_payload, CHILD_WRAP,
};
use readings::{cached_windows, cached_windows_for, Period, QuotaUse, Window};
pub(super) use rejection::{recover_after_success, schedule_rejection};
use wake::{append_paused_subagents, paused_subagents, record_wait, release_due, RESUME, WAIT};
pub(super) use wake::{hold_shared_job_wake, quota_pause_confirmed};

const ACTIVE_MS: i64 = 600_000;
const POLL: Duration = Duration::from_secs(5);
const RESUME_SAFETY_MS: i64 = 90_000;
/// How long past the wake a child stays warm while the woken parent resumes its children one by one.
pub(crate) const CHILD_HOLD_GRACE_MS: i64 = 900_000;
const SETTINGS_KEY: &str = "quota_automation_settings";
const ENABLED: &str =
    "SELECT COALESCE((SELECT json_extract(value_json,'$.enabled') FROM meta WHERE key='quota_automation_settings'),1)";

/// Whether the user lets the server act on quotas. Every write checks this again in its own transaction.
pub(super) fn enabled(c: &rusqlite::Connection) -> rusqlite::Result<bool> {
    c.query_row(ENABLED, [], |r| r.get(0))
}

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    enabled: bool,
    threshold_percent: u8,
    credits_fallback: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true, threshold_percent: 90, credits_fallback: false }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsPatch {
    enabled: Option<bool>,
    threshold_percent: Option<u8>,
    credits_fallback: Option<bool>,
}

/// A session and the route whose quota it spends.
#[derive(Clone)]
struct Target {
    sid: String,
    account: QuotaAccount,
    provider: String,
    model: String,
}

/// The windows past the threshold, by account.
type NearlyUsed = HashMap<QuotaAccount, Vec<Window>>;

impl RuntimeService {
    pub fn quota_automation_get(&self) -> Result<Value> {
        Ok(json!({"config": self.quota_settings()?}))
    }

    fn quota_settings(&self) -> Result<Settings> {
        Ok(self.store.read_with(|c| meta::get(c, SETTINGS_KEY))?.unwrap_or_default())
    }

    pub fn quota_automation_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let patch: SettingsPatch = serde_json::from_value(params["config"].clone()).map_err(|_| Error::invalid())?;
        if patch.threshold_percent.is_some_and(|threshold| !(1..=100).contains(&threshold)) {
            return Err(Error::invalid());
        }
        let settings = self.store.write_with(move |tx, _| {
            let old: Settings = meta::get(tx, SETTINGS_KEY)?.unwrap_or_default();
            let new = Settings {
                enabled: patch.enabled.unwrap_or(old.enabled),
                threshold_percent: patch.threshold_percent.unwrap_or(old.threshold_percent),
                credits_fallback: patch.credits_fallback.unwrap_or(old.credits_fallback),
            };
            meta::set(tx, SETTINGS_KEY, &new)?;
            Ok(new)
        })?;
        self.registry.chatgpt.set_credits_fallback(settings.credits_fallback);
        self.quota_automation_get()
    }

    #[cfg(test)]
    pub(super) fn quota_tick(&self, now: i64) -> Result<()> {
        self.quota_tick_with_switch(now, None)
    }

    /// `switch_account`: a persistent session on this account moves to another one after its current step.
    fn quota_tick_with_switch(&self, now: i64, switch_account: Option<&QuotaAccount>) -> Result<()> {
        let config = self.quota_settings()?;
        self.registry.chatgpt.set_credits_fallback(config.credits_fallback);
        if !config.enabled {
            return Ok(());
        }
        let nearly_used = self.nearly_used(config, now)?;
        if !nearly_used.is_empty() {
            let children = self.running_children();
            self.tell_active_sessions(&nearly_used, now, switch_account)?;
            for child in children {
                self.tell_running_child(child, &nearly_used, now)?;
            }
            team::tick(self, &nearly_used, now)?;
        }
        self.quota_deliver_due(now)
    }

    fn nearly_used(&self, config: Settings, now: i64) -> Result<NearlyUsed> {
        // Every AGY quota probe starts a process of about 200 MB, so look only while an AGY turn is open.
        let open: Vec<String> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT DISTINCT backend_id FROM run WHERE state IN ('starting','running','gated','stopping')",
            )?;
            let rows = q.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        let agy = open.iter().any(|provider| is_agy_route(&self.registry, provider));
        let accounts = [
            claude_account(&self.registry),
            gpt_account(&self.registry),
            agy.then_some(QuotaAccount::AgyGemini),
            agy.then_some(QuotaAccount::AgyArgon),
        ];
        let accounts = accounts.into_iter().flatten().filter_map(|account| {
            let mut windows = cached_windows(&self.registry, &account, now);
            windows.retain(|w| w.used >= f64::from(config.threshold_percent));
            if config.credits_fallback
                && is_chatgpt_route(&self.registry, "chatgpt", &account)
                && self.registry.chatgpt.active_on_credits()
            {
                self.end_of_credits(&mut windows)?;
            }
            (!windows.is_empty()).then_some((account, windows))
        });
        Ok(accounts.collect())
    }

    /// A session that runs on credits by choice is not wrapped up at the threshold of the subscription, unless a
    /// subscription account has quota again. Then it wraps up at the next safe boundary and resumes on that account:
    /// the five-hour window carries this switch.
    fn end_of_credits(&self, windows: &mut Vec<Window>) -> Option<()> {
        if !self.registry.chatgpt.credits_switch_back_ready() {
            return None;
        }
        if !windows.iter().any(|w| w.period == Period::FiveHour) {
            let used = windows.iter().map(|w| w.used).fold(0.0, f64::max);
            let reset = windows.iter().map(|w| w.reset).min()?;
            windows.push(Window { period: Period::FiveHour, used, reset });
        }
        Some(())
    }

    /// The subagents that run now, with the route of their last request.
    fn running_children(&self) -> Vec<(String, String, i64, String, String)> {
        let runs: Vec<_> = {
            let runs = self.registry.subagent_runs.lock().expect("subagent runs");
            runs.iter().map(|(child, run)| (child.clone(), run.parent.clone(), run.started_ms)).collect()
        };
        let baselines = self.registry.cache_keepalive.children.lock().expect("children");
        let route = |child: &str| {
            let request = &baselines.get(child)?.request;
            Some((request.provider_id.as_str().to_owned(), request.model_id.clone()))
        };
        runs.into_iter()
            .filter_map(|(child, parent, started_ms)| {
                let (provider, model) = route(&child)?;
                Some((child, parent, started_ms, provider, model))
            })
            .collect()
    }

    /// The sessions without a parent that run, or that the user wrote to a moment ago.
    fn tell_active_sessions(
        &self,
        nearly_used: &NearlyUsed,
        now: i64,
        switch_account: Option<&QuotaAccount>,
    ) -> Result<()> {
        let active: Vec<(String, String, String, String, Option<String>)> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT s.id,COALESCE(r.backend_id,s.backend_id),COALESCE(r.model_id,s.model_id),
                COALESCE(r.thinking_level,s.current_thinking),r.id
                FROM session s LEFT JOIN run r ON r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')
                WHERE s.parent_session_id IS NULL AND s.state IN ('idle','running') AND (r.id IS NOT NULL OR s.state='running'
                    OR EXISTS(SELECT 1 FROM job j WHERE j.session_id=s.id AND j.state='running')
                    OR EXISTS(SELECT 1 FROM event e WHERE e.stream_id=s.id AND e.at_ms>=?1 AND e.type='input.enqueued'
                    AND COALESCE(json_extract(e.payload_json,'$.role'),'user')='user'))",
            )?;
            let row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
            let rows = q.query_map([now.saturating_sub(ACTIVE_MS)], row)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        for (sid, provider, model, thinking, run) in active {
            let Some(account) = current_account(&self.registry, &provider, &model) else { continue };
            let persistent = thinking == "persistent";
            // Another session may have switched the pool. Never charge its high reading to a persistent run
            // that is bound to another account or to none.
            if persistent
                && provider == "chatgpt"
                && run.and_then(|id| persistent::run_account(&self.registry, &id)).as_ref() != Some(&account)
            {
                continue;
            }
            let Some(windows) = nearly_used.get(&account) else { continue };
            let target = Target { sid, account, provider, model };
            let switch = persistent
                && target.provider == "chatgpt"
                && target.model == harness_providers::chatgpt::persistent::MODEL
                && switch_account == Some(&target.account)
                && windows.iter().any(|w| w.period == Period::FiveHour);
            for &window in windows {
                if switch && window.period == Period::Week {
                    continue;
                }
                if !persistent && has_quota_alternate(&self.registry, &target.provider, &target.account) {
                    warn_about_pool(self, &target, window, now)?;
                } else if team::root_is_ultra(&self.store, &target.sid)? {
                    team::root_notice(self, &target, window, now, switch)?;
                } else {
                    record_notice(self, &target, window, now, switch)?;
                }
            }
        }
        Ok(())
    }

    /// Asks a running subagent to wrap up for the five-hour window, and makes sure that someone resumes it.
    fn tell_running_child(
        &self,
        (child, parent, started_ms, provider, model): (String, String, i64, String, String),
        nearly_used: &NearlyUsed,
        now: i64,
    ) -> Result<()> {
        let Some(account) = current_account(&self.registry, &provider, &model) else { return Ok(()) };
        let windows = nearly_used.get(&account).map_or(&[][..], Vec::as_slice);
        let Some(&window) = windows.iter().find(|w| w.period == Period::FiveHour) else { return Ok(()) };
        if has_quota_alternate(&self.registry, &provider, &account) {
            return Ok(());
        }
        // The parent owns the wake, except for team members: they have wait rows of their own.
        if !team::is_member(&self.store, &child)? {
            let parent_account = notification_session_route(&self.store, &parent)?
                .and_then(|(provider, model)| current_account(&self.registry, &provider, &model));
            let target = Target { sid: parent.clone(), account: account.clone(), provider: provider.clone(), model };
            // It is asked to stop only when it spends the same account.
            if parent_account.as_ref() == Some(&account) {
                record_notice(self, &target, window, now, false)?;
            } else {
                record_wait(&self.store, &target, window.reset)?;
            }
        }
        self.wrap_child(child::RunningChild { id: child, parent, provider, account, started_ms }, window, now)
    }

    pub(crate) async fn run_quota_automation(&self, mut stop: tokio::sync::watch::Receiver<bool>) {
        let mut timer = tokio::time::interval(POLL);
        let mut handoff = tokio::task::JoinSet::new();
        let mut last_attempt = None::<(persistent::Boundary, i64)>;
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! { biased;
                _ = async { let _ = stop.wait_for(|stop| *stop).await; } => break,
                _ = async {
                    timer.tick().await;
                    // status() only loads the local vault if needed; no quota fetch is initiated here.
                    if self.registry.chatgpt.current_account_id().is_none() {
                        let _ = self.registry.chatgpt.status().await;
                    }
                } => {
                    let Ok(_permit) = self.registry.cache_keepalive.hot_probes.enter().await else { continue; };
                    let now = auth::now_ms();
                    let switch = self.preview_persistent_handoff(now).await.unwrap_or_else(|error| {
                        eprintln!("persistent quota preview: {error}");
                        None
                    });
                    let now = auth::now_ms();
                    if let Err(error) = self.quota_tick_with_switch(now, switch.as_ref()) { eprintln!("quota automation: {error}"); }
                    while handoff.try_join_next().is_some() {}
                    if handoff.is_empty() {
                        if let Ok(Some(boundary)) = self.persistent_boundary(now) {
                            if !last_attempt.as_ref().is_some_and(|(old, at)| *old == boundary && now.saturating_sub(*at) < 60_000) {
                                last_attempt = Some((boundary.clone(), now));
                                let svc = self.clone();
                                handoff.spawn(async move {
                                    if let Err(error) = svc.try_persistent_handoff(boundary).await {
                                        eprintln!("persistent quota handoff: {error}");
                                    }
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}
