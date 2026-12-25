//! The make.fun automation: its settings in the machine config, its hourly run, and the loop that starts all automations.

use super::*;
use automation::{latest_session, read_automations, record_failed_start, running_count, ScheduleSpec, AUTO_MAKEFUN_ID};
use harness_store::{meta, StoreError};

pub(super) const DEFAULT_PROMPT: &str = "请寻找适合参加的 make.fun 比赛，在当前工作区内完成任务。没有合适的比赛时单独一行回复 [auto-makefun:none]；完成时单独一行回复 [auto-makefun:done]。";
const HOUR: i64 = 3_600_000;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub enabled: bool,
    limit: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    main_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    main_effort: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_effort: Option<ThinkingLevel>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            limit: 3,
            root: None,
            main_model: None,
            main_effort: None,
            subagent_model: None,
            subagent_effort: None,
        }
    }
}

impl Settings {
    pub(super) fn limit(&self) -> u8 {
        self.limit
    }

    pub(super) fn root(&self) -> Option<&str> {
        self.root.as_deref()
    }

    pub(super) fn main_model(&self) -> Option<&str> {
        self.main_model.as_deref()
    }

    pub(super) fn main_effort(&self) -> Option<ThinkingLevel> {
        self.main_effort
    }

    pub(super) fn subagent_model(&self) -> Option<&str> {
        self.subagent_model.as_deref()
    }

    pub(super) fn subagent_effort(&self) -> Option<ThinkingLevel> {
        self.subagent_effort
    }

    pub(super) fn from_automation(a: &automation::WorkflowAutomation) -> Self {
        Self {
            enabled: a.enabled,
            limit: a.concurrency_limit,
            root: a.workspace_root.clone(),
            main_model: a.main_model.clone(),
            main_effort: a.main_effort,
            subagent_model: a.subagent_model.clone(),
            subagent_effort: a.subagent_effort,
        }
    }

    pub fn parse(value: &Value) -> Result<Self> {
        let mut cfg: Self = serde_json::from_value(value.clone()).map_err(|_| Error::invalid())?;
        cfg.root = cfg.root.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        if let Some(raw) = &cfg.root {
            let path = Path::new(raw);
            if !path.is_absolute() || raw.contains('\0') || path.components().any(|c| matches!(c, Component::ParentDir))
            {
                return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
            }
        }
        if !(1..=10).contains(&cfg.limit) {
            return Err(Error::invalid());
        }
        Ok(cfg)
    }

    pub(super) fn effective_root(&self) -> Result<PathBuf> {
        if let Some(path) = &self.root {
            return Ok(PathBuf::from(path));
        }
        let home = harness_process::harness_home().ok_or_else(|| Error::rpc(-32603, "HARNESS_HOME_UNAVAILABLE"))?;
        std::path::absolute(home.join("makefun")).map_err(|_| Error::rpc(-32603, "MAKEFUN_WORKSPACE"))
    }
}

pub(super) fn settings(store: &Store) -> Result<Settings> {
    let raw: Option<String> = store.read_with(|db| Ok(db.query_row(
        "SELECT (SELECT json_extract(body_json,'$.auto_makefun') FROM config_entry WHERE scope='machine' AND owner_id='default')",
        [], |r| r.get(0))?))?;
    Ok(raw.map(|v| serde_json::from_str(&v)).transpose()?.unwrap_or_default())
}

pub(super) fn has_completion_marker(text: &str) -> bool {
    text.lines().any(|line| matches!(line.trim(), "[auto-makefun:none]" | "[auto-makefun:done]"))
}

/// Asks for one run at the next check, whatever the hour. A switch of the service in between does not lose it.
pub(super) fn run_soon(tx: &rusqlite::Transaction<'_>) -> std::result::Result<(), StoreError> {
    meta::set(tx, "makefun:slot", &-1)
}

fn next_hour(store: &Store, now: i64) -> Result<i64> {
    Ok(store.read_with(|db| Ok(automation::next_hour_ms(db, now)?))?)
}

// Fixed: do NOT drop due hourly runs if the runtime woke up >5s past the boundary;
// durable slot claiming in `meta` prevents double-firing the same slot.
fn due(now: i64, target: i64) -> bool {
    automation::is_due(now, target)
}

impl RuntimeService {
    pub(super) fn makefun_status(&self, out: &mut Value) -> Result<()> {
        let (running, last, reason) = self.store.read_with(|db| {
            let running = running_count(db, &self.pending_submissions, AUTO_MAKEFUN_ID)?;
            Ok((running, latest_session(db, AUTO_MAKEFUN_ID)?, meta::get::<Value>(db, "makefun:last_failure")?))
        })?;
        out["running"] = json!(running);
        out["next_hour_ms"] = json!(next_hour(&self.store, auth::now_ms())?);
        if let Some(last) = last {
            out["latest"] = last;
        }
        if let Some(reason) = reason {
            out["last_skip"] = reason;
        }
        Ok(())
    }

    pub(super) fn validate_makefun(&self, config: &Settings) -> Result<()> {
        if config.main_model.is_none()
            && config.main_effort.is_none()
            && config.subagent_model.is_none()
            && config.subagent_effort.is_none()
        {
            return Ok(());
        }
        let mut router = self.load_tier_config("_makefun", Tier::Med, None)?;
        self.makefun_routes(config, &mut router).map(drop).map_err(|reason| {
            record_failed_start(&self.store, AUTO_MAKEFUN_ID, &reason);
            Error::rpc(-32019, automation::ROUTE_REFUSED)
        })
    }

    // The slot is consumed even when full. A negative slot is an explicit enable,
    // never an inference from process startup or from an earlier missing hour.
    fn claim_makefun(&self, now: i64, hourly: bool) -> Result<bool> {
        let pending = self.pending_submissions.clone();
        Ok(self.store.write_with(move |tx, _| {
            let (automations, _) = read_automations(tx)?;
            // With any other schedule it is started like all other automations.
            let hourly_makefun =
                |a: &&automation::WorkflowAutomation| a.id == AUTO_MAKEFUN_ID && a.schedule == ScheduleSpec::Hourly;
            let Some(makefun) = automations.iter().find(hourly_makefun).filter(|a| a.enabled) else {
                return Ok(false);
            };
            let slot = automation::next_hour_ms(tx, now)? - HOUR;
            let claimed = tx.execute(
                "UPDATE meta SET value_json=CAST(?1 AS TEXT) WHERE key='makefun:slot'
                AND (value_json='-1' OR (?2 AND CAST(value_json AS INTEGER) < ?1))",
                (slot, hourly),
            )?;
            Ok(claimed > 0 && running_count(tx, &pending, AUTO_MAKEFUN_ID)? < usize::from(makefun.concurrency_limit))
        })?)
    }

    /// Resolve against the workspace's ordinary tier bindings and the same enabled
    /// pool as session.create. Never inherit auto effort, Persistent or Ultra.
    pub(super) fn makefun_routes(
        &self,
        config: &Settings,
        router: &mut TierRouterConfig,
    ) -> std::result::Result<(TierBindingTarget, TierBindingTarget), String> {
        let registry = &self.registry;
        let table = registry.capability_table();
        let ready = |id: &str| {
            registry
                .catalog_available(id)
                .unwrap_or_else(|| registry.get_provider(id).is_some_and(|p| p.has_key && p.provider.is_some()))
        };
        // Match ordinary creation: last tier, or the UI's ready Med / first ready tier.
        // Deliberately discard the saved effort and both automatic selection flags.
        router.baseline_tier = auto_selection::last(&self.store)
            .map(|s| s.baseline_tier)
            .or_else(|| {
                router
                    .tier_bindings
                    .iter()
                    .filter(|b| {
                        ready(b.primary.provider_id.as_str())
                            || b.fallback.as_ref().is_some_and(|t| ready(t.provider_id.as_str()))
                    })
                    .min_by_key(|b| b.tier != Tier::Med)
                    .map(|b| b.tier)
            })
            .unwrap_or(Tier::Low);
        let validate = |model: &str,
                        requested: Option<ThinkingLevel>,
                        preferred: Option<ThinkingLevel>|
         -> std::result::Result<TierBindingTarget, String> {
            let (provider, name) =
                model.split_once('/').ok_or_else(|| format!("The model must be written as provider/model: {model}"))?;
            let entry = registry
                .get_provider(provider)
                .filter(|_| ready(provider))
                .ok_or_else(|| format!("The provider {provider} is not set up or not available"))?;
            let cap =
                table.resolve(provider, &entry.kind, name).ok_or_else(|| format!("The model is not known: {model}"))?;
            let item = router
                .enabled_pool
                .iter()
                .find(|m| m.provider_id.as_str() == provider && m.model_id == cap.model_id)
                .ok_or_else(|| format!("The model is not enabled or not available: {model}"))?;
            let levels = &cap.supported_thinking_levels;
            let supports = |effort: &ThinkingLevel| {
                *effort != ThinkingLevel::Persistent
                    && (levels.contains(effort)
                        || (*effort == ThinkingLevel::Max
                            && harness_providers::capabilities::advertised_upper_effort(levels, *effort)
                                == Some(ThinkingLevel::XHigh)))
            };
            let effort = requested
                .or_else(|| preferred.filter(supports))
                .or_else(|| Some(item.default_thinking).filter(supports))
                .or_else(|| levels.iter().copied().find(supports))
                .ok_or_else(|| format!("{model} has no thinking level that fits here"))?;
            if !supports(&effort) {
                return Err(format!("{model} cannot use the thinking level {} here", effort.as_str()));
            }
            Ok(TierBindingTarget {
                provider_id: item.provider_id.clone(),
                model_id: item.model_id.clone(),
                default_thinking: effort,
            })
        };
        let main = if let Some(model) = &config.main_model {
            validate(model, config.main_effort, None)
        } else {
            let binding = router
                .tier_bindings
                .iter()
                .find(|b| b.tier == router.baseline_tier)
                .ok_or_else(|| "The default tier of new sessions is not set up".to_owned())?;
            let selected = if ready(binding.primary.provider_id.as_str()) {
                &binding.primary
            } else {
                binding.fallback.as_ref().unwrap_or(&binding.primary)
            };
            validate(
                &format!("{}/{}", selected.provider_id, selected.model_id),
                config.main_effort,
                Some(selected.default_thinking),
            )
        }
        .map_err(|e| format!("Main session: {e}"))?;
        let child = match (config.subagent_model.as_deref(), config.subagent_effort) {
            (None, None) => Ok(main.clone()),
            (None, effort) => validate(&format!("{}/{}", main.provider_id, main.model_id), effort, None),
            (Some(model), effort) => validate(model, effort, None),
        }
        .map_err(|e| format!("Subagent: {e}"))?;
        Ok((main, child))
    }

    async fn launch_makefun(&self) -> Result<()> {
        let (automations, _) = self.store.read_with(read_automations)?;
        let makefun = automations.iter().find(|a| a.id == AUTO_MAKEFUN_ID).ok_or_else(Error::not_found)?;
        self.launch_automation(&self.automation_device(makefun)?, makefun, None).await.map(drop)
    }

    /// The sessions of all automations whose first turn said that the work is done, but that no archive followed because
    /// the service ended before. A session that went on with a second turn is a conversation and stays.
    fn recover_archives(&self) -> Result<Vec<(String, String)>> {
        let finished = self.store.read_with(|db| {
            let mut first_turns = db.prepare(
                "SELECT s.id, f.run_id, s.settings_json, (SELECT m.payload_json FROM event m
                    WHERE m.stream_id=s.id AND m.run_id=f.run_id AND m.type='message.finalized'
                    AND json_extract(m.payload_json,'$.role')='assistant' ORDER BY m.seq DESC LIMIT 1)
                 FROM session s JOIN event f ON f.stream_id=s.id AND f.type='run.finished'
                 WHERE s.state='idle' AND json_extract(s.settings_json,'$.origin') IN ('auto_makefun','automation')
                 AND json_extract(f.payload_json,'$.status')='succeeded' AND f.run_id IS NOT NULL
                 AND f.seq=(SELECT min(seq) FROM event WHERE stream_id=s.id AND type='run.finished')
                 AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=s.id AND type='session.changed'
                    AND json_extract(payload_json,'$.patch.archived') IS NOT NULL)",
            )?;
            let rows = first_turns.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<(String, String, String, Option<String>)>>>()?)
        })?;
        let complete = |settings: &str, answer: Option<String>| {
            let answer: Value = serde_json::from_str(&answer?).ok()?;
            let settings: Value = serde_json::from_str(settings).ok()?;
            automation::is_complete(&settings, &sessions::finalized_text(&self.store, &answer)).then_some(())
        };
        Ok(finished
            .into_iter()
            .filter_map(|(session, run, settings, answer)| complete(&settings, answer).map(|()| (session, run)))
            .collect())
    }

    pub(crate) async fn run_automations(&self, mut stop: tokio::sync::watch::Receiver<bool>) {
        let state = &self.registry.automation;
        let mut target = next_hour(&self.store, auth::now_ms()).unwrap_or_else(|_| auth::now_ms() + 30_000);
        match self.recover_archives() {
            Ok(rows) => state.archives.lock().unwrap().extend(rows),
            Err(e) => eprintln!("make.fun archive recovery: {e}"),
        }
        let mut check = true;
        loop {
            let now = auth::now_ms();
            let hourly = due(now, target);
            if now >= target || target - now > HOUR {
                target = next_hour(&self.store, now).unwrap_or(now + 30_000);
            }
            if !self.hot_drain.load(Ordering::Acquire) && !*stop.borrow() {
                let archives = std::mem::take(&mut *state.archives.lock().unwrap());
                for (sid, run) in archives {
                    if let Err(e) = self.archive_automation_session(sid, run).await {
                        eprintln!("automation archive: {e}");
                    }
                }
                if check || hourly {
                    let result = async {
                        if self.claim_makefun(now, hourly)? {
                            self.launch_makefun().await?;
                        }
                        Ok::<_, Error>(())
                    }
                    .await;
                    if let Err(error) = result {
                        self.automation_failed(AUTO_MAKEFUN_ID, &error);
                    }
                    check = false;
                }
                self.tick_generic_automations(now).await;
            }
            let wait = (target - auth::now_ms()).clamp(1, 30_000) as u64;
            tokio::select! {
                biased;
                _ = stop.wait_for(|v| *v) => return,
                _ = state.wake.notified() => check = true,
                _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
