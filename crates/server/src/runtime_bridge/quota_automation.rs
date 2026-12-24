//! Account-scoped quota policy. A due recovery becomes an ordinary durable actor notification.
use super::*;

#[cfg(test)]
#[path = "quota_automation_tests.rs"]
mod tests;

#[path = "quota_persistent.rs"]
pub(super) mod persistent;

#[path = "quota_team.rs"]
pub(super) mod team;

const ACTIVE_MS: i64 = 600_000;
const POLL: Duration = Duration::from_secs(5);
const RESUME_SAFETY_MS: i64 = 90_000;
/// 唤醒时间过后仍为子代理保活的时长：主会话被唤醒后要逐个续用它们。
/// How long past the wake a child stays warm while the woken parent resumes its children one by one.
pub(crate) const CHILD_HOLD_GRACE_MS: i64 = 900_000;
const CHILD_WRAP: &str = "请立即收尾：只快速完成当前这一步，然后结束并提交最终报告，写清已完成并验证的结果、未完成事项和下一步。不要开始新工作。额度重置后主会话会被唤醒，再续用你继续。";
const SETTINGS: &str = "SELECT COALESCE((SELECT value_json FROM meta WHERE key='quota_automation_settings'), '{}')";
pub(super) const ENABLED: &str =
    "SELECT COALESCE((SELECT json_extract(value_json,'$.enabled') FROM meta WHERE key='quota_automation_settings'),1)";
const RESUME: &str =
    "额度已恢复，请读账本继续。先核对台账或交接文档和当前工作状态，从停下的步骤接续；不要重做已验证的工作。";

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
            Self::FiveHour => "请只快速完成当前这一步，保存进度并更新台账（若没有，请写一份交接说明，记下已验证结果、未完成事项和下一步）。不要开始新任务或再派子代理。请停在可恢复的检查点，等额度重置后再继续。运行中的子代理会同时收到收尾通知；重置后你会被唤醒，届时再续用它们。",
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
    if harness_providers::claude_bridge::claude_api_key_mode() {
        return None;
    }
    registry.claude_bridge().map(|b| {
        // The SDK choices share credentials; interactive CLI uses its own configuration.
        if b.channel() == harness_providers::ClaudeChannel::InteractiveCli { "claude:cli" } else { "claude:sdk" }.into()
    })
}

fn gpt_account(registry: &ProviderRegistry) -> Option<String> {
    registry.chatgpt.current_account_key().map(|key| format!("gpt:{key}"))
}

pub(super) fn current_account(registry: &ProviderRegistry, provider: &str, model: &str) -> Option<String> {
    let entry = registry.get_provider(provider)?;
    match crate::usage::provider_class(&entry.kind) {
        "claude-bridge" => claude_account(registry),
        "gpt" => gpt_account(registry),
        "agy" => {
            registry.agy_bridge().map(|_| harness_providers::agy_bridge::bucket_for_model(model).as_str().to_owned())
        }
        _ => None,
    }
}

pub(super) fn notification_session_route(store: &Store, sid: &str) -> Result<Option<(String, String)>> {
    Ok(store.read_with(|c| {
        let mut q = c.prepare(
            "SELECT COALESCE(r.backend_id,s.backend_id),COALESCE(r.model_id,s.model_id)
            FROM session s LEFT JOIN run r ON r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')
            WHERE s.id=?1",
        )?;
        let mut rows = q.query([sid])?;
        Ok(if let Some(r) = rows.next()? { Some((r.get(0)?, r.get(1)?)) } else { None })
    })?)
}

fn cached_windows(registry: &ProviderRegistry, account: &str, now: i64) -> Vec<Window> {
    cached_windows_for(registry, account, now, QuotaUse::Automation)
}

#[derive(Clone, Copy)]
enum QuotaUse {
    Automation,
    Keeper,
}

impl QuotaUse {
    // A stale notice must not permanently retire a keeper. Use each window's own
    // sample, not the last report time: weekly updates can retain an older 5h row.
    fn accepts(self, observed: Option<i64>, now: i64) -> bool {
        matches!(self, Self::Automation)
            || observed.is_some_and(|at| (-5_000..=300_000).contains(&now.saturating_sub(at)))
    }
}

fn cached_windows_for(registry: &ProviderRegistry, account: &str, now: i64, usage: QuotaUse) -> Vec<Window> {
    let mut windows = Vec::new();
    // Inspect weekly first, so a handoff can be written before the 5h stop request.
    for period in [Period::Week, Period::FiveHour] {
        let sample = if account.starts_with("claude:") {
            registry.claude_bridge().and_then(|b| {
                let raw = b.cached_usage();
                if raw["stale"] != false {
                    return None;
                }
                let w = raw["windows"].as_array()?.iter().find(|w| w["id"] == period.id())?;
                if !usage.accepts(w["observed_at_ms"].as_i64(), now) {
                    return None;
                }
                Some((w["used_percent"].as_f64()?, w["reset_at_ms"].as_i64()?))
            })
        } else if let Some(key) = account.strip_prefix("gpt:") {
            let Some(quota) = registry.chatgpt.quota_snapshot_for_key(key) else { continue };
            let length = if period == Period::FiveHour { 300 } else { 10080 };
            quota
                .windows
                .iter()
                .find(|w| {
                    w.limit_id == "codex"
                        && w.window_minutes == length
                        && now.saturating_sub(w.observed_at_ms) <= 300_000
                        && usage.accepts(Some(w.observed_at_ms), now)
                })
                .and_then(|w| Some((w.used_percent, w.reset_at_ms?)))
        } else if account.starts_with("agy:") {
            registry.agy_usage(false).and_then(|cache| {
                if cache.stale || !usage.accepts(cache.observed_at_ms, now) {
                    return None;
                }
                let snap = cache.snapshot?;
                let bucket = if account == "agy:argon" { snap.argon } else { snap.gemini };
                let w = if period == Period::FiveHour { bucket.five_hour } else { bucket.weekly }?;
                Some(((1.0 - w.remaining_fraction) * 100.0, harness_providers::parse_quota_reset_time(&w.reset_time)?))
            })
        } else {
            None
        };
        if let Some((used, reset)) = sample.filter(|(used, reset)| (0.0..=100.0).contains(used) && *reset > now) {
            windows.push(Window { period, used, reset });
        }
    }
    windows
}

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
        store.read_with(|c| Ok(c.query_row("SELECT MAX(reset_at_ms) FROM (
                SELECT reset_at_ms FROM quota_wait WHERE session_id=?1 AND account=?3
                UNION ALL SELECT reset_at_ms FROM quota_notice WHERE session_id=?2 AND account=?3 AND window='five_hour' AND reset_at_ms>=?4)",
            (parent, child, &account, floor), |r| r.get::<_, Option<i64>>(0))?)).ok().flatten()
            .map(|reset| reset.saturating_add(RESUME_SAFETY_MS))
    }
}

// Kept separate from job_notification until due: ordinary users and restart recovery
// must not consume or deliver a future quota wake early.
const WAIT: &str = "INSERT INTO quota_wait(session_id,account,provider_id,model_id,reset_at_ms,rejected)
    VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id,account) DO UPDATE SET
        provider_id=excluded.provider_id, model_id=excluded.model_id,
        reset_at_ms=MAX(quota_wait.reset_at_ms,excluded.reset_at_ms),
        rejected=MAX(quota_wait.rejected,excluded.rejected)";

/// Sessions with queued results on the same rejected account need their own durable resume.
pub(super) fn hold_shared_job_wake(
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

fn notification(target: &Target, kind: &str, reset: i64, summary: &str) -> (String, String) {
    let id =
        format!("{kind}:{}", blake3::hash(json!([target.sid, target.account, reset]).to_string().as_bytes()).to_hex());
    let payload = json!({"job_id":id,"job_kind":kind,"status":"ready","summary":summary,
        "quota_account":target.account,"provider_id":target.provider,"model_id":target.model,"reset_at_ms":reset});
    (id, payload.to_string())
}

/// A quota warning is not proof that work was paused. Match the original
/// account, provider, model and live wait before accepting a wrap receipt.
pub(super) fn quota_pause_confirmed(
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
        if !db.query_row(ENABLED, [], |row| row.get::<_, bool>(0))? {
            return Ok(false);
        }
        if let Some(notice) = wrap {
            return Ok(notice_kind(notice) == Some("quota.wrap")
                && notice["reset_at_ms"] == reset
                && notice["quota_account"] == account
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

fn record_notice(dispatcher: &Dispatcher, target: &Target, window: Window, now: i64, warn_only: bool) -> Result<()> {
    record_notice_with_switch(dispatcher, target, window, now, warn_only, false)
}

fn record_notice_with_switch(
    dispatcher: &Dispatcher,
    target: &Target,
    window: Window,
    now: i64,
    warn_only: bool,
    switch: bool,
) -> Result<()> {
    let Window { period, used, reset } = window;
    let warning = format!(
        "订阅额度提醒：{}已用 {used:.1}%，已安排{}。",
        period.label(),
        if warn_only {
            "当前有备用账号，不暂停任务"
        } else if switch {
            "收尾当前一步后切换账号并继续"
        } else if period == Period::FiveHour {
            "收尾，重置后将自动唤醒"
        } else {
            "写交接文档"
        }
    );
    let minutes = reset.saturating_sub(now).saturating_add(59_999) / 60_000;
    let summary = if switch {
        persistent::SWITCH_NOTICE.to_owned()
    } else {
        format!(
            "【Harness 额度自动通知】{}已用 {used:.1}%，约 {minutes} 分钟后重置。{}",
            period.label(),
            period.instructions()
        )
    };
    let (id, payload) =
        notification(target, if warn_only { "quota.pool_warning" } else { period.notice() }, reset, &summary);
    let target = target.clone();
    dispatcher.commit(|store| Ok(store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? { return Ok(()); }
        // A still-high reading must not replace an earlier recovery that has come due.
        if !warn_only && period == Period::FiveHour && tx.query_row("SELECT EXISTS(SELECT 1 FROM quota_wait
            WHERE session_id=?1 AND account=?2 AND reset_at_ms<=?3) OR EXISTS(SELECT 1 FROM job_notification
            WHERE session_id=?1 AND kind='quota.resume' AND delivered_at IS NULL
            AND json_extract(payload,'$.quota_account')=?2)", (&target.sid,&target.account,now), |r| r.get::<_,bool>(0))? {
            return Ok(());
        }
        if warn_only {
            // A pool warning is not a pause receipt. In particular it must not be
            // counted as a paused child or suppress a later genuine wrap.
            let inserted = tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                SELECT ?1,id,last_seq+1,'provider.warning',1,?3,?4 FROM stream WHERE id=?2
                ON CONFLICT(event_id) DO NOTHING", (format!("evt_{id}"), &target.sid, now,
                json!({"code":"QUOTA_HIGH","provider_id":target.provider,"message":warning,"window":period.id(),
                    "used_percent":used,"reset_at_ms":reset}).to_string()))?;
            if inserted != 0 { tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [&target.sid])?; }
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

/// 给运行中的子代理记一次收尾，通知随它的下一个工具结果送达；子代理从不被额度自动唤醒。
/// Marks a running child for wrap-up; the notice rides its next tool result. Children are never woken by quota.
fn record_child_notice(
    registry: &ProviderRegistry,
    store: &Store,
    child: &str,
    account: &str,
    window: Window,
    now: i64,
) -> Result<()> {
    let Window { period, used, reset } = window;
    let (sid, account) = (child.to_owned(), account.to_owned());
    let fresh = store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? {
            return Ok(0);
        }
        Ok(tx.execute(
            "INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
             SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
             ON CONFLICT(session_id,account,window) DO UPDATE SET reset_at_ms=excluded.reset_at_ms
             WHERE quota_notice.reset_at_ms<=?5",
            (&sid, &account, period.id(), reset, now),
        )?)
    })?;
    if fresh > 0 {
        let minutes = reset.saturating_sub(now).saturating_add(59_999) / 60_000;
        registry.cache_keepalive.child_quota_notes.lock().expect("child quota notes").insert(
            child.to_owned(),
            format!("【Harness 额度自动通知】{}已用 {used:.1}%，约 {minutes} 分钟后重置。{CHILD_WRAP}", period.label()),
        );
    }
    Ok(())
}

/// Called only for the terminal provider failure of an actual session turn, never for an isolated probe.
fn rejected_at_key(account: &str, provider: &str, model: &str) -> String {
    format!("quota_rejected_at:{}", json!([account, provider, model]))
}

/// A run that started after the latest rejection and succeeded proves this route has quota again.
/// Its own scheduled wake stays; peers held on the same route become due now and get their one merged wake.
pub(super) fn recover_after_success(registry: &ProviderRegistry, store: &Store, sid: &str, run: &str) -> Result<()> {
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

#[test]
fn quota_weekly_and_unknown_429_backoff() {
    let t = |s| harness_providers::parse_quota_reset_time(s).unwrap();
    assert_eq!(
        harness_providers::quota_reset_from_message(
            "You've hit your weekly limit · resets Jan 2, 3:30pm (Asia/Shanghai)",
            t("2026-12-31T23:00:00Z")
        ),
        Some(t("2027-01-02T07:30:00Z"))
    );
    assert_eq!(
        [1, 2, 3, 4, 5, 255].map(harness_providers::quota_backoff_ms),
        [300_000, 600_000, 1_200_000, 2_400_000, 3_600_000, 3_600_000]
    );
}

pub(super) fn schedule_rejection(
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

// The legacy path keeps its original lookup. On the team path, cards
// already follow their own wait and completion rules, so omit them here.
const PAUSED_SUBAGENTS: &str = "SELECT COALESCE(json_extract(s.settings_json,'$.subagent_name'),s.id) FROM session s
     JOIN quota_notice n ON n.session_id=s.id WHERE s.parent_session_id=?1 AND n.account=?2 AND n.window='five_hour'
     AND n.reset_at_ms BETWEEN ?3 AND ?4 AND s.state<>'deleted'
     AND (NOT ?5 OR NOT EXISTS(SELECT 1 FROM team_card WHERE child=s.id))
     ORDER BY s.created_at_ms";

fn paused_subagent_params(target: &Target, reset: i64, ordinary_only: bool) -> (&str, &str, i64, i64, bool) {
    (&target.sid, &target.account, reset.saturating_sub(3_600_000), reset.saturating_add(600_000), ordinary_only)
}

fn append_paused_subagents(summary: &mut String, paused: &[String]) {
    if !paused.is_empty() {
        summary.push_str(&format!("\n以下子代理因额度收尾暂停：{}。核对它们的报告后，对还有未完成事项的逐个用 subagent 的 resume 唤醒继续；已完成的不用唤醒。", paused.join("、")));
    }
}

/// Wake text. When the session itself runs on another provider, only its subagents were paused:
/// say so, instead of the generic "resume from the ledger" that reads as if the main session stopped.
fn resume_summary(own_route: bool, paused: &[String]) -> String {
    if !own_route && !paused.is_empty() {
        return format!("子代理 {} 之前因额度用完收尾暂停，现在额度已恢复；本会话自身没有暂停，照常继续当前工作即可。核对这些子代理的报告后，对还有未完成事项的逐个用 subagent 的 resume 唤醒继续；已完成的不用唤醒。", paused.join("、"));
    }
    let mut summary = RESUME.to_owned();
    append_paused_subagents(&mut summary, paused);
    summary
}

fn release_due(store: &Store, target: &Target, reset: i64, now: i64) -> Result<()> {
    let (paused, own_route): (Vec<String>, bool) = store.read_with(|c| {
        let mut q = c.prepare(PAUSED_SUBAGENTS)?;
        let rows = q.query_map(paused_subagent_params(target, reset, false), |r| r.get(0))?;
        let paused = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        let backend: Option<String> =
            c.query_row("SELECT backend_id FROM session WHERE id=?1", [&target.sid], |r| r.get(0)).ok();
        Ok((paused, backend.is_none_or(|b| b == target.provider)))
    })?;
    let summary = resume_summary(own_route, &paused);
    let (id, payload) = notification(target, "quota.resume", reset, &summary);
    let target = target.clone();
    store.write_with(move |tx, _| {
        if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))?
            || harness_store::job_notifications::job_wakes_paused_for_quota(tx, &target.sid)?
        {
            return Ok(());
        }
        let taken = tx.execute(
            "DELETE FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms=?3
            AND EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))",
            (&target.sid, &target.account, reset),
        )?;
        if taken > 0 {
            harness_store::enqueue_job_notification_in_tx(tx, &id, &target.sid, "quota.resume", &payload, now)?;
        }
        Ok(())
    })?;
    Ok(())
}

pub(super) fn has_quota_alternate(registry: &ProviderRegistry, provider: &str, account: &str) -> bool {
    if account.starts_with("agy:") {
        return is_agy_route(registry, provider) && registry.agy_accounts.can_rotate_to_another_account();
    }
    is_chatgpt_route(registry, provider, account) && registry.chatgpt.can_rotate_to_another_account()
}

fn is_agy_route(registry: &ProviderRegistry, provider: &str) -> bool {
    registry.get_provider(provider).is_some_and(|entry| crate::usage::provider_class(&entry.kind) == "agy")
}

fn is_chatgpt_route(registry: &ProviderRegistry, provider: &str, account: &str) -> bool {
    account.starts_with("gpt:")
        && registry.get_provider(provider).is_some_and(|entry| crate::usage::provider_class(&entry.kind) == "gpt")
}

fn notice_kind(payload: &Value) -> Option<&str> {
    payload["kind"].as_str().or_else(|| payload["job_kind"].as_str())
}

pub(super) fn stale_chatgpt_wrap(registry: &ProviderRegistry, payload: &Value) -> bool {
    if notice_kind(payload) != Some("quota.wrap") {
        return false;
    }
    let (Some(provider), Some(account)) = (payload["provider_id"].as_str(), payload["quota_account"].as_str()) else {
        return false;
    };
    is_chatgpt_route(registry, provider, account) && gpt_account(registry).is_some_and(|active| active != account)
}

pub(super) fn route_matches(registry: &ProviderRegistry, payload: &Value) -> bool {
    if payload["persistent_handoff"].is_object() {
        return notice_kind(payload) == Some("quota.resume")
            && payload["provider_id"] == "chatgpt"
            && payload["model_id"] == harness_providers::chatgpt::persistent::MODEL
            && payload["quota_account"] == payload["persistent_handoff"]["to"]
            && persistent::target_ready(registry, payload);
    }
    match (payload["provider_id"].as_str(), payload["model_id"].as_str(), payload["quota_account"].as_str()) {
        (Some(provider), Some(model), Some(account)) => {
            if notice_kind(payload) == Some("quota.resume") && is_chatgpt_route(registry, provider, account) {
                registry.chatgpt.has_available_account()
            } else {
                current_account(registry, provider, model).as_deref() == Some(account)
            }
        }
        _ => false,
    }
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
        // 运行中的子代理：(子会话, 父会话, provider, model)。
        let children: Vec<(String, String, String, String)> = {
            let runs: Vec<(String, String)> = self
                .registry
                .subagent_runs
                .lock()
                .expect("subagent runs")
                .iter()
                .map(|(child, run)| (child.clone(), run.parent.clone()))
                .collect();
            let baselines = self.registry.cache_keepalive.children.lock().expect("children");
            runs.into_iter()
                .filter_map(|(child, parent)| {
                    let request = &baselines.get(&child)?.request;
                    let route = (request.provider_id.as_str().to_owned(), request.model_id.clone());
                    Some((child, parent, route.0, route.1))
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
        for (child, parent, provider, model) in children {
            if team::is_member(&self.store, &child)? {
                continue;
            }
            let Some(account) = current_account(&self.registry, &provider, &model) else {
                continue;
            };
            let Some(window) = cache.get(&account).and_then(|w| w.iter().find(|w| w.period == Period::FiveHour)) else {
                continue;
            };
            if has_quota_alternate(&self.registry, &provider, &account) {
                continue;
            }
            // The parent owns the wake. It is asked to stop only when it spends the same account.
            let parent_account =
                self.session_route(&parent)?.and_then(|(p, m)| current_account(&self.registry, &p, &m));
            let target = Target { sid: parent, account: account.clone(), provider, model };
            if parent_account.as_deref() == Some(account.as_str()) {
                record_notice(&self.dispatcher, &target, *window, now, false)?;
            } else {
                let reset = window.reset;
                self.store.write_with(move |tx, _| {
                    tx.execute(WAIT, (&target.sid, &target.account, &target.provider, &target.model, reset, false))?;
                    Ok(())
                })?;
            }
            record_child_notice(&self.registry, &self.store, &child, &account, *window, now)?;
        }
        team::tick(self, &cache, now)?;
        self.quota_deliver_due(now)
    }

    /// 会话当前回合（没有则会话设置）使用的通道和模型。
    fn session_route(&self, sid: &str) -> Result<Option<(String, String)>> {
        notification_session_route(&self.store, sid)
    }

    fn quota_deliver_due(&self, now: i64) -> Result<()> {
        let due = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT w.session_id,w.account,w.provider_id,w.model_id,w.reset_at_ms
                FROM quota_wait w JOIN session s ON s.id=w.session_id WHERE w.reset_at_ms<=?1
                AND s.state IN ('idle','running')
                AND (EXISTS(SELECT 1 FROM team_card WHERE child=w.session_id)
                    OR NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||w.session_id AND value_json<>json_quote('quota')))",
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
        // An unadmitted handoff may have lost its target on restart or a
        // manual switch. At the original reset, retire that reservation and
        // release the intact wait through the ordinary resume path exactly once.
        for (target, reset) in &due {
            if target.provider == "chatgpt" && target.model == harness_providers::chatgpt::persistent::MODEL {
                persistent::expire_reservation(&self.store, target, *reset, now)?;
            }
        }
        // Keep the original wait key for receipts, but a due ChatGPT wake can use the pool.
        let due = due
            .into_iter()
            .filter(|(target, _)| {
                if is_chatgpt_route(&self.registry, &target.provider, &target.account) {
                    self.registry.chatgpt.has_available_account()
                } else {
                    current_account(&self.registry, &target.provider, &target.model).as_deref()
                        == Some(target.account.as_str())
                }
            })
            .collect();
        team::release(&self.store, due, now)?;
        let pending = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT n.session_id,n.payload,n.id,
               NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||n.session_id AND value_json<>json_quote('quota'))
               AND NOT EXISTS(SELECT 1 FROM quota_wait w WHERE w.session_id=n.session_id AND w.rejected=1
                   AND w.account=json_extract(n.payload,'$.quota_account'))
               FROM job_notification n JOIN session s ON s.id=n.session_id
               WHERE n.delivered_at IS NULL AND n.kind IN ('quota.wrap','quota.handoff','quota.resume') AND s.state IN ('idle','running')")?;
            let rows = q.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,bool>(3)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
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
        for sid in sessions {
            // 自动唤醒不重建执行体已退出的会话：原因没消除时会反复开回合、反复退出。等用户操作时再重建。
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
                st._job_notifications.wake_urgent();
                // The idle wake only fires between turns; a wrap-up notice must reach a long turn.
            }
        }
        Ok(())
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

#[cfg(test)]
#[test]
fn resume_summary_names_subagents_when_only_they_paused() {
    let names = vec!["art12".to_owned()];
    let child_only = resume_summary(false, &names);
    assert!(
        child_only.starts_with("子代理 art12")
            && child_only.contains("本会话自身没有暂停")
            && child_only.contains("resume"),
        "{child_only}"
    );
    assert!(!child_only.contains("请读账本继续"));
    let own = resume_summary(true, &names);
    assert!(own.starts_with(RESUME) && own.contains("以下子代理因额度收尾暂停：art12"));
    assert_eq!(resume_summary(false, &[]), RESUME);
}
