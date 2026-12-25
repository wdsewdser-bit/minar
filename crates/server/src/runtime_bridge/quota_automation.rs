//! Account-scoped quota policy. A due recovery becomes an ordinary durable actor notification.
use super::*;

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

use accounts::{claude_account, gpt_account, is_agy_route, is_chatgpt_route, usage_bucket};
pub(super) use accounts::{
    current_account, has_quota_alternate, notification_session_route, route_matches, stale_chatgpt_wrap,
};
use notice::{notice_kind, notification, record_notice, record_notice_with_switch, warning_payload, CHILD_WRAP};
use readings::{cached_windows, cached_windows_for, Period, QuotaUse, Window};
pub(super) use rejection::{recover_after_success, schedule_rejection};
use wake::{append_paused_subagents, paused_subagent_params, release_due, PAUSED_SUBAGENTS, RESUME, WAIT};
pub(super) use wake::{hold_shared_job_wake, quota_pause_confirmed};

const ACTIVE_MS: i64 = 600_000;
const POLL: Duration = Duration::from_secs(5);
const RESUME_SAFETY_MS: i64 = 90_000;
/// 唤醒时间过后仍为子代理保活的时长：主会话被唤醒后要逐个续用它们。
/// How long past the wake a child stays warm while the woken parent resumes its children one by one.
pub(crate) const CHILD_HOLD_GRACE_MS: i64 = 900_000;
const SETTINGS: &str = "SELECT COALESCE((SELECT value_json FROM meta WHERE key='quota_automation_settings'), '{}')";
pub(super) const ENABLED: &str =
    "SELECT COALESCE((SELECT json_extract(value_json,'$.enabled') FROM meta WHERE key='quota_automation_settings'),1)";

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

#[derive(Clone)]
struct Target {
    sid: String,
    account: String,
    provider: String,
    model: String,
}

impl RuntimeService {
    pub fn quota_automation_get(&self) -> Result<Value> {
        let raw: String = self.store.read_with(|c| Ok(c.query_row(SETTINGS, [], |r| r.get(0))?))?;
        let config: Settings = serde_json::from_str(&raw)?;
        Ok(json!({"config":config}))
    }

    pub fn quota_automation_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let patch: SettingsPatch = serde_json::from_value(params["config"].clone()).map_err(|_| Error::invalid())?;
        if patch.threshold_percent.is_some_and(|threshold| !(1..=100).contains(&threshold)) {
            return Err(Error::invalid());
        }
        self.store.write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES ('quota_automation_settings',json_object(
                'enabled',COALESCE(json(?1),json('true')),'threshold_percent',COALESCE(?2,90),'credits_fallback',COALESCE(json(?3),json('false'))))
                ON CONFLICT(key) DO UPDATE SET value_json=json_set(value_json,
                '$.enabled',COALESCE(json(?1),value_json -> '$.enabled'),'$.threshold_percent',COALESCE(?2,json_extract(value_json,'$.threshold_percent')),
                '$.credits_fallback',COALESCE(json(?3),value_json -> '$.credits_fallback',json('false')))",
                (patch.enabled.map(|enabled| if enabled { "true" } else { "false" }),patch.threshold_percent,
                patch.credits_fallback.map(|on| if on { "true" } else { "false" })))?;
            Ok(())
        })?;
        let current = self.quota_automation_get()?;
        self.registry.chatgpt.set_credits_fallback(current["config"]["credits_fallback"] == true);
        Ok(current)
    }

    #[cfg(test)]
    pub(super) fn quota_tick(&self, now: i64) -> Result<()> {
        self.quota_tick_with_switch(now, None)
    }

    fn quota_tick_with_switch(&self, now: i64, switch_account: Option<&str>) -> Result<()> {
        let raw: String = self.store.read_with(|c| Ok(c.query_row(SETTINGS, [], |r| r.get(0))?))?;
        let config: Settings = serde_json::from_str(&raw)?;
        self.registry.chatgpt.set_credits_fallback(config.credits_fallback);
        if !config.enabled {
            return Ok(());
        }
        // 每查一次 AGY 额度都要起一个约 200 MB 的进程，所以只在有 AGY 回合时才看。
        // Every AGY quota probe starts a process of about 200 MB, so look only while an AGY turn is open.
        let open: Vec<String> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT DISTINCT backend_id FROM run WHERE state IN ('starting','running','gated','stopping')",
            )?;
            let rows = q.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })?;
        let agy = open.iter().any(|provider| is_agy_route(&self.registry, provider));
        let accounts = [
            claude_account(&self.registry),
            gpt_account(&self.registry),
            agy.then(|| "agy:gemini".into()),
            agy.then(|| "agy:argon".into()),
        ];
        let cache: HashMap<_, _> = accounts
            .into_iter()
            .flatten()
            .filter_map(|account| {
                let mut windows = cached_windows(&self.registry, &account, now);
                windows.retain(|w| w.used >= f64::from(config.threshold_percent));
                if config.credits_fallback
                    && is_chatgpt_route(&self.registry, "chatgpt", &account)
                    && self.registry.chatgpt.active_on_credits()
                {
                    // Running on credits by choice: the subscription threshold must not wrap the job up,
                    // unless a subscription account has quota again. Then wrap up at the next safe
                    // boundary and resume on it (the 5h row carries the persistent switch).
                    if !self.registry.chatgpt.credits_switch_back_ready() {
                        return None;
                    }
                    if !windows.iter().any(|w| w.period == Period::FiveHour) {
                        let used = windows.iter().map(|w| w.used).fold(0.0, f64::max);
                        let reset = windows.iter().map(|w| w.reset).min()?;
                        windows.push(Window { period: Period::FiveHour, used, reset });
                    }
                }
                (!windows.is_empty()).then_some((account, windows))
            })
            .collect();
        // Running subagents: (child, parent, provider, model, start of the run).
        let children: Vec<(String, String, String, String, i64)> = {
            let runs: Vec<(String, String, i64)> = self
                .registry
                .subagent_runs
                .lock()
                .expect("subagent runs")
                .iter()
                .map(|(child, run)| (child.clone(), run.parent.clone(), run.started_ms))
                .collect();
            let baselines = self.registry.cache_keepalive.children.lock().expect("children");
            runs.into_iter()
                .filter_map(|(child, parent, started_ms)| {
                    let request = &baselines.get(&child)?.request;
                    let route = (request.provider_id.as_str().to_owned(), request.model_id.clone());
                    Some((child, parent, route.0, route.1, started_ms))
                })
                .collect()
        };
        if cache.is_empty() {
            return self.quota_deliver_due(now);
        }
        let candidates = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT s.id,COALESCE(r.backend_id,s.backend_id),COALESCE(r.model_id,s.model_id),
                COALESCE(r.thinking_level,s.current_thinking),r.id
                FROM session s LEFT JOIN run r ON r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')
                WHERE s.parent_session_id IS NULL AND s.state IN ('idle','running') AND (r.id IS NOT NULL OR s.state='running'
                    OR EXISTS(SELECT 1 FROM job j WHERE j.session_id=s.id AND j.state='running')
                    OR EXISTS(SELECT 1 FROM event e WHERE e.stream_id=s.id AND e.at_ms>=?1 AND e.type='input.enqueued'
                    AND COALESCE(json_extract(e.payload_json,'$.role'),'user')='user'))")?;
            let rows = q.query_map([now.saturating_sub(ACTIVE_MS)], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        for (sid, provider, model, thinking, run) in candidates {
            let Some(account) = current_account(&self.registry, &provider, &model) else {
                continue;
            };
            // A different session may have switched the pool. Never charge its
            // high reading to an unbound or differently pinned Persistent run.
            if thinking == "persistent"
                && provider == "chatgpt"
                && run.as_deref().and_then(|id| persistent::run_account(&self.registry, id)).as_ref() != Some(&account)
            {
                continue;
            }
            let Some(windows) = cache.get(&account) else {
                continue;
            };
            let target = Target { sid, account, provider, model };
            let switch = thinking == "persistent"
                && target.provider == "chatgpt"
                && target.model == harness_providers::chatgpt::persistent::MODEL
                && switch_account == Some(target.account.as_str())
                && windows.iter().any(|w| w.period == Period::FiveHour);
            for window in windows {
                if switch && window.period == Period::Week {
                    continue;
                }
                let warn_only =
                    thinking != "persistent" && has_quota_alternate(&self.registry, &target.provider, &target.account);
                if !warn_only && team::root_is_ultra(&self.store, &target.sid)? {
                    team::root_notice(self, &target, *window, now, switch)?;
                } else {
                    record_notice_with_switch(&self.dispatcher, &target, *window, now, warn_only, switch)?;
                }
            }
        }
        for (child, parent, provider, model, started_ms) in children {
            let Some(account) = current_account(&self.registry, &provider, &model) else {
                continue;
            };
            let Some(window) = cache.get(&account).and_then(|w| w.iter().find(|w| w.period == Period::FiveHour)) else {
                continue;
            };
            if has_quota_alternate(&self.registry, &provider, &account) {
                continue;
            }
            // The parent owns the wake, except for team members: they have wait rows of their own.
            if !team::is_member(&self.store, &child)? {
                // It is asked to stop only when it spends the same account.
                let parent_account =
                    self.session_route(&parent)?.and_then(|(p, m)| current_account(&self.registry, &p, &m));
                let own = parent_account.as_deref() == Some(account.as_str());
                let target =
                    Target { sid: parent.clone(), account: account.clone(), provider: provider.clone(), model };
                if own {
                    record_notice(&self.dispatcher, &target, *window, now, false)?;
                } else {
                    let reset = window.reset;
                    self.store.write_with(move |tx, _| {
                        tx.execute(
                            WAIT,
                            (&target.sid, &target.account, &target.provider, &target.model, reset, false),
                        )?;
                        Ok(())
                    })?;
                }
            }
            self.wrap_child(child::RunningChild { id: child, parent, provider, account, started_ms }, *window, now)?;
        }
        team::tick(self, &cache, now)?;
        self.quota_deliver_due(now)
    }

    /// 会话当前回合（没有则会话设置）使用的通道和模型。
    fn session_route(&self, sid: &str) -> Result<Option<(String, String)>> {
        notification_session_route(&self.store, sid)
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
                    if let Err(error) = self.quota_tick_with_switch(now, switch.as_deref()) { eprintln!("quota automation: {error}"); }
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
