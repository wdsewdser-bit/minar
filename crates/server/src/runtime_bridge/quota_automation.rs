//! Account-scoped quota policy. A due recovery becomes an ordinary durable actor notification.
use super::*;

#[cfg(test)]
#[path = "quota_automation_tests.rs"]
mod tests;

const ACTIVE_MS: i64 = 600_000;
const POLL: Duration = Duration::from_secs(5);
const RESUME_SAFETY_MS: i64 = 90_000;
const SETTINGS: &str =
    "SELECT COALESCE((SELECT value_json FROM meta WHERE key='quota_automation_settings'), '{}')";
pub(super) const ENABLED: &str = "SELECT COALESCE((SELECT json_extract(value_json,'$.enabled') FROM meta WHERE key='quota_automation_settings'),1)";
const RESUME: &str = "额度已恢复，请读账本继续。先核对台账或交接文档和当前工作状态，从停下的步骤接续；不要重做已验证的工作。";

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    enabled: bool,
    threshold_percent: u8,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_percent: 90,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsPatch {
    enabled: Option<bool>,
    threshold_percent: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Period {
    Week,
    FiveHour,
}
impl Period {
    fn id(self) -> &'static str {
        match self {
            Self::Week => "seven_day",
            Self::FiveHour => "five_hour",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Week => "周额度",
            Self::FiveHour => "5 小时额度",
        }
    }
    fn notice(self) -> &'static str {
        match self {
            Self::Week => "quota.handoff",
            Self::FiveHour => "quota.wrap",
        }
    }
    fn instructions(self) -> &'static str {
        match self {
            Self::Week => "请现在更新台账或交接文档；若没有，请在工作目录新建 HANDOFF.md。写清目标和授权范围、已完成并验证的结果、当前状态、下一步、关键文件和验证命令，确保新会话无需上下文也能接手。写完告诉用户文档路径，再继续手头工作，并在阶段结束时更新文档。",
            Self::FiveHour => "请只快速完成当前这一步，保存进度并更新台账（若没有，请写一份交接说明，记下已验证结果、未完成事项和下一步）。不要开始新任务或再派子代理。请停在可恢复的检查点，等额度重置后再继续。",
        }
    }
}

#[derive(Clone, Copy)]
struct Window {
    period: Period,
    used: f64,
    reset: i64,
}

#[derive(Clone)]
struct Target {
    sid: String,
    account: String,
    provider: String,
    model: String,
}

fn claude_account(registry: &ProviderRegistry) -> Option<String> {
    registry.claude_bridge().map(|b| {
        // The SDK choices share credentials; interactive CLI uses its own configuration.
        if b.channel() == harness_providers::ClaudeChannel::InteractiveCli {
            "claude:cli"
        } else {
            "claude:sdk"
        }
        .into()
    })
}

fn gpt_account(registry: &ProviderRegistry) -> Option<String> {
    registry
        .chatgpt
        .current_account_id()
        .map(|id| format!("gpt:{}", blake3::hash(id.as_bytes()).to_hex()))
}

fn current_account(registry: &ProviderRegistry, provider: &str, model: &str) -> Option<String> {
    let entry = registry.get_provider(provider)?;
    match crate::usage::provider_class(&entry.kind) {
        "claude-bridge" => claude_account(registry),
        "gpt" => gpt_account(registry),
        "agy" => registry.agy_bridge().map(|_| {
            harness_providers::agy_bridge::bucket_for_model(model)
                .as_str()
                .to_owned()
        }),
        _ => None,
    }
}

fn cached_windows(registry: &ProviderRegistry, account: &str, now: i64) -> Vec<Window> {
    let mut windows = Vec::new();
    // Inspect weekly first, so a handoff can be written before the 5h stop request.
    for period in [Period::Week, Period::FiveHour] {
        let sample = if account.starts_with("claude:") {
            registry.claude_bridge().and_then(|b| {
                let raw = b.cached_usage();
                if raw["stale"] != false {
                    return None;
                }
                let w = raw["windows"]
                    .as_array()?
                    .iter()
                    .find(|w| w["id"] == period.id())?;
                Some((w["used_percent"].as_f64()?, w["reset_at_ms"].as_i64()?))
            })
        } else if account.starts_with("gpt:") {
            let quota = registry.chatgpt.quota.lock().unwrap();
            let length = if period == Period::FiveHour {
                300
            } else {
                10080
            };
            quota
                .windows
                .iter()
                .find(|w| {
                    w.limit_id == "codex"
                        && w.window_minutes == length
                        && now.saturating_sub(w.observed_at_ms) <= 300_000
                })
                .and_then(|w| Some((w.used_percent, w.reset_at_ms?)))
        } else if account.starts_with("agy:") {
            registry.agy_bridge().and_then(|b| {
                let cache = b.cached_usage();
                if cache.stale {
                    return None;
                }
                let snap = cache.snapshot?;
                let bucket = if account == "agy:argon" {
                    snap.argon
                } else {
                    snap.gemini
                };
                let w = if period == Period::FiveHour {
                    bucket.five_hour
                } else {
                    bucket.weekly
                }?;
                Some((
                    (1.0 - w.remaining_fraction) * 100.0,
                    harness_providers::parse_quota_reset_time(&w.reset_time)?,
                ))
            })
        } else {
            None
        };
        if let Some((used, reset)) =
            sample.filter(|(used, reset)| (0.0..=100.0).contains(used) && *reset > now)
        {
            windows.push(Window {
                period,
                used,
                reset,
            });
        }
    }
    windows
}

impl ProviderRegistry {
    /// Earliest pending quota wake (reset + resume delay) for a session, if any.
    pub(crate) fn quota_wake_at_ms(&self, sid: &str) -> Option<i64> {
        let store = self.store()?;
        store.read_with(|c| Ok(c.query_row("SELECT MIN(reset_at_ms) FROM quota_wait WHERE session_id=?1",
            [sid], |r| r.get::<_, Option<i64>>(0))?)).ok().flatten()
            .map(|reset| reset.saturating_add(RESUME_SAFETY_MS))
    }
}

// Kept separate from job_notification until due: ordinary users and restart recovery
// must not consume or deliver a future quota wake early.
const WAIT: &str =
    "INSERT INTO quota_wait(session_id,account,provider_id,model_id,reset_at_ms,rejected)
    VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id,account) DO UPDATE SET
        provider_id=excluded.provider_id, model_id=excluded.model_id,
        reset_at_ms=MAX(quota_wait.reset_at_ms,excluded.reset_at_ms),
        rejected=MAX(quota_wait.rejected,excluded.rejected)";

fn notification(target: &Target, kind: &str, reset: i64, summary: &str) -> (String, String) {
    let id = format!(
        "{kind}:{}",
        blake3::hash(
            json!([target.sid, target.account, reset])
                .to_string()
                .as_bytes()
        )
        .to_hex()
    );
    let payload = json!({"job_id":id,"job_kind":kind,"status":"ready","summary":summary,
        "quota_account":target.account,"provider_id":target.provider,"model_id":target.model,"reset_at_ms":reset});
    (id, payload.to_string())
}

fn record_notice(dispatcher: &Dispatcher, target: &Target, window: Window, now: i64) -> Result<()> {
    let Window {
        period,
        used,
        reset,
    } = window;
    let warning = format!(
        "订阅额度提醒：{}已用 {used:.1}%，已安排{}。",
        period.label(),
        if period == Period::FiveHour {
            "收尾，重置后将自动唤醒"
        } else {
            "写交接文档"
        }
    );
    let minutes = reset.saturating_sub(now).saturating_add(59_999) / 60_000;
    let summary = format!(
        "【Harness 额度自动通知】{}已用 {used:.1}%，约 {minutes} 分钟后重置。{}",
        period.label(),
        period.instructions()
    );
    let (id, payload) = notification(target, period.notice(), reset, &summary);
    let target = target.clone();
    dispatcher.commit(|store| Ok(store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? { return Ok(()); }
        // A still-high reading must not replace an earlier recovery that has come due.
        if period == Period::FiveHour && tx.query_row("SELECT EXISTS(SELECT 1 FROM quota_wait
            WHERE session_id=?1 AND account=?2 AND reset_at_ms<=?3) OR EXISTS(SELECT 1 FROM job_notification
            WHERE session_id=?1 AND kind='quota.resume' AND delivered_at IS NULL
            AND json_extract(payload,'$.quota_account')=?2)", (&target.sid,&target.account,now), |r| r.get::<_,bool>(0))? {
            return Ok(());
        }
        // Never use a changed reset timestamp to re-notify before the prior period expires.
        let fresh = tx.execute("INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
             SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
             ON CONFLICT(session_id,account,window) DO UPDATE SET reset_at_ms=excluded.reset_at_ms
             WHERE quota_notice.reset_at_ms<=?5", (&target.sid,&target.account,period.id(),reset,now))?;
        if fresh == 0 { return Ok(()); }
        let seq: i64 = tx.query_row("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq", [&target.sid], |r| r.get(0))?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES (?1,?2,?3,'provider.warning',1,?4,?5)", (format!("evt_{id}"),&target.sid,seq,now,
            json!({"code":"QUOTA_HIGH","provider_id":target.provider,"message":warning,"window":period.id(),"used_percent":used,"reset_at_ms":reset}).to_string()))?;
        harness_store::enqueue_job_notification_in_tx(tx,&id,&target.sid,period.notice(),&payload,now)?;
        if period == Period::FiveHour {
            tx.execute(WAIT, (&target.sid,&target.account,&target.provider,&target.model,reset,false))?;
        }
        Ok(())
    })?))
}

/// Called only for the terminal provider failure of an actual session turn, never for an isolated probe.
pub(super) fn schedule_rejection(
    registry: &ProviderRegistry,
    sid: &str,
    run: &str,
    error: &ProviderError,
) -> Result<bool> {
    let ProviderError::RateLimited {
        message,
        retry_after_ms,
    } = error
    else {
        return Ok(false);
    };
    let Some(store) = registry.store() else {
        return Ok(false);
    };
    if !store.read_with(|c| Ok(c.query_row(ENABLED, [], |r| r.get::<_, bool>(0))?))? {
        return Ok(false);
    }
    let route: Option<(String, String)> = store.read_with(|c| {
        let mut q =
            c.prepare("SELECT backend_id,model_id FROM run WHERE id=?1 AND session_id=?2")?;
        let mut rows = q.query((run, sid))?;
        Ok(if let Some(r) = rows.next()? {
            Some((r.get(0)?, r.get(1)?))
        } else {
            None
        })
    })?;
    let Some((provider, model)) = route else {
        return Ok(false);
    };
    let Some(account) = current_account(registry, &provider, &model) else {
        return Ok(false);
    };
    let now = auth::now_ms();
    let reset = harness_providers::quota_reset_from_message(message, now)
        .or_else(|| {
            cached_windows(registry, &account, now)
                .into_iter()
                .filter(|w| w.used >= 100.0)
                .map(|w| w.reset)
                .max()
        })
        .or_else(|| now.checked_add(i64::try_from((*retry_after_ms)?).ok()?))
        .filter(|reset| *reset > now);
    let Some(reset) = reset else {
        return Ok(false);
    };
    let sid = sid.to_owned();
    Ok(store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? { return Ok(false); }
        tx.execute(WAIT, (&sid,&account,&provider,&model,reset,true))?;
        // If an earlier wake was already queued, the new provider reset supersedes it.
        tx.execute("UPDATE job_notification SET delivered_at=?3 WHERE session_id=?1 AND delivered_at IS NULL
            AND kind='quota.resume' AND json_extract(payload,'$.quota_account')=?2", (sid,account,now))?;
        Ok(true)
    })?)
}

fn release_due(store: &Store, target: &Target, reset: i64, now: i64) -> Result<()> {
    let (id, payload) = notification(target, "quota.resume", reset, RESUME);
    let target = target.clone();
    store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))?
            || harness_store::job_notifications::job_wakes_paused(tx, &target.sid)?
        {
            return Ok(());
        }
        let taken = tx.execute(
            "DELETE FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms=?3
            AND EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))",
            (&target.sid, &target.account, reset),
        )?;
        if taken > 0 {
            harness_store::enqueue_job_notification_in_tx(
                tx,
                &id,
                &target.sid,
                "quota.resume",
                &payload,
                now,
            )?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Only matching configured accounts can spend a quota notification. In particular,
/// switching or signing out of ChatGPT cannot resume an earlier account's work on the new one.
pub(super) fn route_matches(registry: &ProviderRegistry, payload: &Value) -> bool {
    match (
        payload["provider_id"].as_str(),
        payload["model_id"].as_str(),
        payload["quota_account"].as_str(),
    ) {
        (Some(provider), Some(model), Some(account)) => {
            current_account(registry, provider, model).as_deref() == Some(account)
        }
        _ => false,
    }
}

impl RuntimeService {
    pub fn quota_automation_get(&self) -> Result<Value> {
        let raw: String = self
            .store
            .read_with(|c| Ok(c.query_row(SETTINGS, [], |r| r.get(0))?))?;
        let config: Settings = serde_json::from_str(&raw)?;
        Ok(json!({"config":config}))
    }

    pub fn quota_automation_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let patch: SettingsPatch =
            serde_json::from_value(params["config"].clone()).map_err(|_| Error::invalid())?;
        if patch
            .threshold_percent
            .is_some_and(|threshold| !(1..=100).contains(&threshold))
        {
            return Err(Error::invalid());
        }
        self.store.write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES ('quota_automation_settings',json_object(
                'enabled',COALESCE(json(?1),json('true')),'threshold_percent',COALESCE(?2,90)))
                ON CONFLICT(key) DO UPDATE SET value_json=json_set(value_json,
                '$.enabled',COALESCE(json(?1),value_json -> '$.enabled'),'$.threshold_percent',COALESCE(?2,json_extract(value_json,'$.threshold_percent')))",
                (patch.enabled.map(|enabled| if enabled { "true" } else { "false" }),patch.threshold_percent))?;
            Ok(())
        })?;
        self.quota_automation_get()
    }

    fn quota_tick(&self, now: i64) -> Result<()> {
        let raw: String = self
            .store
            .read_with(|c| Ok(c.query_row(SETTINGS, [], |r| r.get(0))?))?;
        let config: Settings = serde_json::from_str(&raw)?;
        if !config.enabled {
            return Ok(());
        }
        let accounts = [
            claude_account(&self.registry),
            gpt_account(&self.registry),
            Some("agy:gemini".into()),
            Some("agy:argon".into()),
        ];
        let cache: HashMap<_, _> = accounts
            .into_iter()
            .flatten()
            .filter_map(|account| {
                let mut windows = cached_windows(&self.registry, &account, now);
                windows.retain(|w| w.used >= f64::from(config.threshold_percent));
                (!windows.is_empty()).then_some((account, windows))
            })
            .collect();
        if cache.is_empty() {
            return self.quota_deliver_due(now);
        }
        let candidates = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT s.id,COALESCE(r.backend_id,s.backend_id),COALESCE(r.model_id,s.model_id)
                FROM session s LEFT JOIN run r ON r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')
                WHERE s.parent_session_id IS NULL AND s.state IN ('idle','running') AND (r.id IS NOT NULL OR s.state='running'
                    OR EXISTS(SELECT 1 FROM job j WHERE j.session_id=s.id AND j.state='running')
                    OR EXISTS(SELECT 1 FROM event e WHERE e.stream_id=s.id AND e.at_ms>=?1 AND e.type='input.enqueued'
                    AND COALESCE(json_extract(e.payload_json,'$.role'),'user')='user'))")?;
            let rows = q.query_map([now.saturating_sub(ACTIVE_MS)], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        for (sid, provider, model) in candidates {
            let Some(account) = current_account(&self.registry, &provider, &model) else {
                continue;
            };
            let Some(windows) = cache.get(&account) else {
                continue;
            };
            let target = Target {
                sid,
                account,
                provider,
                model,
            };
            for window in windows {
                record_notice(&self.dispatcher, &target, *window, now)?;
            }
        }
        self.quota_deliver_due(now)
    }

    fn quota_deliver_due(&self, now: i64) -> Result<()> {
        let due = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT w.session_id,w.account,w.provider_id,w.model_id,w.reset_at_ms
                FROM quota_wait w JOIN session s ON s.id=w.session_id WHERE w.reset_at_ms<=?1
                AND s.state IN ('idle','running')
                AND NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||w.session_id)",
            )?;
            let rows = q.query_map([now.saturating_sub(RESUME_SAFETY_MS)], |r| {
                Ok((
                    Target {
                        sid: r.get(0)?,
                        account: r.get(1)?,
                        provider: r.get(2)?,
                        model: r.get(3)?,
                    },
                    r.get::<_, i64>(4)?,
                ))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        for (target, reset) in due {
            if current_account(&self.registry, &target.provider, &target.model).as_deref()
                == Some(target.account.as_str())
            {
                // A stale high meter is not a veto once the reset grace period expires.
                release_due(&self.store, &target, reset, now)?;
            }
        }
        let pending = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT n.session_id,n.payload FROM job_notification n JOIN session s ON s.id=n.session_id
               WHERE n.delivered_at IS NULL AND n.kind IN ('quota.wrap','quota.handoff','quota.resume') AND s.state IN ('idle','running')
               AND NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||n.session_id)
               AND NOT EXISTS(SELECT 1 FROM quota_wait w WHERE w.session_id=n.session_id AND w.rejected=1
                   AND w.account=json_extract(n.payload,'$.quota_account'))")?;
            let rows = q.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        let sessions: BTreeSet<_> = pending
            .into_iter()
            .filter_map(|(sid, payload)| {
                let payload = serde_json::from_str(&payload).ok()?;
                route_matches(&self.registry, &payload).then_some(sid)
            })
            .collect();
        for sid in sessions {
            if let Err(error) = self.ensure_session(&sid) {
                eprintln!("could not wake quota notification for {sid}: {error}");
                continue;
            }
            if let Some(st) = self.sessions.lock().expect("sessions").get(&sid) {
                st.session_tool_runner.jobs.wake_notifications();
                st._job_notifications.wake_urgent();
                // The idle wake only fires between turns; a wrap-up notice must reach a long turn.
            }
        }
        Ok(())
    }

    pub(crate) async fn run_quota_automation(&self, mut stop: tokio::sync::watch::Receiver<bool>) {
        let mut timer = tokio::time::interval(POLL);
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
                    if let Err(error) = self.quota_tick(auth::now_ms()) { eprintln!("quota automation: {error}"); }
                }
            }
        }
    }
}
