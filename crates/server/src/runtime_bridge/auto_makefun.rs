//! Machine automation adapter for `auto_makefun` on top of the generic automation engine.
use super::*;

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
    pub(super) fn limit(&self) -> u8 { self.limit }
    pub(super) fn root(&self) -> Option<&str> { self.root.as_deref() }
    pub(super) fn main_model(&self) -> Option<&str> { self.main_model.as_deref() }
    pub(super) fn main_effort(&self) -> Option<ThinkingLevel> { self.main_effort }
    pub(super) fn subagent_model(&self) -> Option<&str> { self.subagent_model.as_deref() }
    pub(super) fn subagent_effort(&self) -> Option<ThinkingLevel> { self.subagent_effort }
    pub(super) fn from_automation(a: &super::automation::WorkflowAutomation) -> Self {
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
        cfg.root = cfg
            .root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(raw) = &cfg.root {
            let path = Path::new(raw);
            if !path.is_absolute()
                || raw.contains('\0')
                || path.components().any(|c| matches!(c, Component::ParentDir))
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
        let home =
            crate::harness_home().map_err(|_| Error::rpc(-32603, "HARNESS_HOME_UNAVAILABLE"))?;
        std::path::absolute(home.join("makefun"))
            .map_err(|_| Error::rpc(-32603, "MAKEFUN_WORKSPACE"))
    }
}

pub(super) fn settings(store: &Store) -> Result<Settings> {
    let raw: Option<String> = store.read_with(|db| Ok(db.query_row(
        "SELECT (SELECT json_extract(body_json,'$.auto_makefun') FROM config_entry WHERE scope='machine' AND owner_id='default')",
        [], |r| r.get(0))?))?;
    Ok(raw
        .map(|v| serde_json::from_str(&v))
        .transpose()?
        .unwrap_or_default())
}

pub(super) fn has_completion_marker(text: &str) -> bool {
    text.lines()
        .any(|line| matches!(line.trim(), "[auto-makefun:none]" | "[auto-makefun:done]"))
}

fn marker(text: &str) -> bool {
    has_completion_marker(text)
}

fn command(id: String) -> Value {
    json!({"id":id, "created_at_ms":auth::now_ms()})
}

// Compute a local wall-clock boundary, including zones with fractional UTC offsets.
pub(super) fn next_hour_ms(store: &Store, now: i64) -> Result<i64> {
    next_hour(store, now)
}

fn next_hour(store: &Store, now: i64) -> Result<i64> {
    let local: i64 = store.read_with(move |db| {
        Ok(db.query_row(
            "SELECT unixepoch(?1,'unixepoch','localtime')",
            [now / 1000],
            |r| r.get(0),
        )?)
    })?;
    Ok(now + HOUR - (local * 1000 + now % 1000).rem_euclid(HOUR))
}

// Fixed: do NOT drop due hourly runs if the runtime woke up >5s past the boundary;
// durable slot claiming in `meta` prevents double-firing the same slot.
fn due(now: i64, target: i64) -> bool {
    super::automation::is_due(now, target)
}

fn running_count(
    tx: &rusqlite::Connection,
    pending: &Mutex<HashMap<String, usize>>,
) -> std::result::Result<usize, rusqlite::Error> {
    let mut stmt = tx.prepare(
        "SELECT s.id, EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id
                AND r.state IN ('starting','running','gated','stopping')) FROM session s
                WHERE s.parent_session_id IS NULL AND s.state NOT IN ('archived','deleted')
                AND json_extract(s.settings_json,'$.origin')='auto_makefun'",
    )?;
    let mut rows = stmt.query([])?;
    let pending = pending.lock().unwrap();
    let mut running = 0;
    while let Some(row) = rows.next()? {
        if row.get::<_, bool>(1)? || pending.contains_key(&row.get::<_, String>(0)?) {
            running += 1;
        }
    }
    Ok(running)
}

impl RuntimeService {
    pub(super) fn makefun_status(&self, out: &mut Value) -> Result<()> {
        let (running,last,reason)=self.store.read_with(|db| {
            let last:Option<String>=db.query_row("SELECT (SELECT json_object('id',id,'title',title,'at',created_at_ms) FROM session WHERE parent_session_id IS NULL AND state!='deleted' AND json_extract(settings_json,'$.origin')='auto_makefun' ORDER BY created_at_ms DESC LIMIT 1)",[],|r|r.get(0))?;
            let reason:Option<String>=db.query_row("SELECT (SELECT value_json FROM meta WHERE key='makefun:last_failure')",[],|r|r.get(0))?;
            Ok((running_count(db,&self.pending_submissions)?,last,reason))
        })?;
        out["running"] = json!(running);
        out["next_hour_ms"] = json!(next_hour(&self.store, auth::now_ms())?);
        if let Some(last) = last {
            out["latest"] = serde_json::from_str(&last)?;
        }
        if let Some(reason) = reason {
            out["last_skip"] = serde_json::from_str(&reason)?;
        }
        Ok(())
    }

    fn makefun_failure(&self, reason: &str) {
        eprintln!("make.fun: {reason}");
        let raw = json!(reason).to_string();
        if let Err(err) = self.store.write_with(move |tx, _| {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key,value_json) VALUES('makefun:last_failure',?1)",
                [raw],
            )?;
            Ok(())
        }) {
            eprintln!("make.fun status: {err}");
        }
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
        self.makefun_routes(config, &mut router).map(|_| ())
    }
    // Attribute internal commands to the managing device that configured automation.
    // Never turn a settings change into a root grant or store a device token.
    pub(super) fn makefun_device(&self) -> Result<Device> {
        let (mut device, scopes) = self.store.read_with(|db| Ok(db.query_row(
            "SELECT d.id,d.label,d.auth_revision,d.created_at_ms,d.expires_at_ms,d.revoked_at_ms,d.scopes_json
             FROM config_entry c JOIN device d ON d.id=json_extract(c.body_json,'$.makefun_owner')
             WHERE c.scope='machine' AND c.owner_id='default'", [], |r| Ok((Device {
                id:r.get(0)?,label:r.get(1)?,auth_revision:r.get(2)?,created_at_ms:r.get(3)?,
                expires_at_ms:r.get(4)?,revoked_at_ms:r.get(5)?,scopes:vec![]
             },r.get::<_,String>(6)?)))?))?;
        device.scopes = serde_json::from_str(&scopes)?;
        auth::Auth::new(self.store.clone()).current(&device, auth::now_ms())?;
        device.require(harness_types::DeviceScope::Manage)?;
        device.require(harness_types::DeviceScope::Send)?;
        Ok(device)
    }

    // The slot is consumed even when full. A negative slot is an explicit enable,
    // never an inference from process startup or from an earlier missing hour.
    fn claim_makefun(&self, now: i64, hourly: bool) -> Result<bool> {
        let slot = next_hour(&self.store, now)? - HOUR;
        let pending = self.pending_submissions.clone();
        Ok(self.store.write_with(move |tx, _| {
            let config: Option<String> = tx.query_row(
                "SELECT (SELECT json_extract(body_json,'$.auto_makefun') FROM config_entry WHERE scope='machine' AND owner_id='default')",
                [], |r| r.get(0))?;
            let Some(config) = config else { return Ok(false); };
            let cfg: Settings = serde_json::from_str(&config)?;
            if !cfg.enabled { return Ok(false); }
            // If `auto-makefun` was customized to a non-Hourly schedule via `automation.save`,
            // `tick_generic_automations` owns its scheduling instead of the hourly slot.
            let custom_schedule: Option<String> = tx
                .query_row(
                    "SELECT (SELECT value_json FROM meta WHERE key='workflow_automations:v1')",
                    [],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            if let Some(raw_list) = custom_schedule {
                if let Ok(list) = serde_json::from_str::<Vec<super::automation::WorkflowAutomation>>(&raw_list) {
                    if let Some(entry) = list.iter().find(|a| a.id == super::automation::AUTO_MAKEFUN_ID) {
                        if !matches!(entry.schedule, super::automation::ScheduleSpec::Hourly) {
                            return Ok(false);
                        }
                    }
                }
            }
            let claimed = tx.execute("UPDATE meta SET value_json=CAST(?1 AS TEXT) WHERE key='makefun:slot'
                AND (value_json='-1' OR (?2 AND CAST(value_json AS INTEGER) < ?1))", (slot,hourly))?;
            if claimed == 0 { return Ok(false); }
            Ok(running_count(tx,&pending)? < usize::from(cfg.limit))
        })?)
    }

    /// Resolve against the workspace's ordinary tier bindings and the same enabled
    /// pool as session.create. Never inherit auto effort, Persistent or Ultra.
    pub(super) fn makefun_routes(
        &self,
        config: &Settings,
        router: &mut TierRouterConfig,
    ) -> Result<(TierBindingTarget, TierBindingTarget)> {
        let registry = &self.registry;
        let table = registry.capability_table();
        let ready = |id: &str| {
            registry.catalog_available(id).unwrap_or_else(|| {
                registry
                    .get_provider(id)
                    .is_some_and(|p| p.has_key && p.provider.is_some())
            })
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
                            || b.fallback
                                .as_ref()
                                .is_some_and(|t| ready(t.provider_id.as_str()))
                    })
                    .min_by_key(|b| b.tier != Tier::Med)
                    .map(|b| b.tier)
            })
            .unwrap_or(Tier::Low);
        let validate = |model: &str,
                        requested: Option<ThinkingLevel>,
                        preferred: Option<ThinkingLevel>|
         -> std::result::Result<TierBindingTarget, String> {
            let (provider, name) = model
                .split_once('/')
                .ok_or_else(|| format!("模型格式应为 provider/model：{model}"))?;
            let entry = registry
                .get_provider(provider)
                .filter(|_| ready(provider))
                .ok_or_else(|| format!("供应商 {provider} 未配置或不可用"))?;
            let cap = table
                .resolve(provider, &entry.kind, name)
                .ok_or_else(|| format!("未找到模型能力：{model}"))?;
            let item = router
                .enabled_pool
                .iter()
                .find(|m| m.provider_id.as_str() == provider && m.model_id == cap.model_id)
                .ok_or_else(|| format!("模型未启用或不可用：{model}"))?;
            let levels = &cap.supported_thinking_levels;
            let supports = |effort: &ThinkingLevel| {
                *effort != ThinkingLevel::Persistent
                    && (levels.contains(effort)
                        || (*effort == ThinkingLevel::Max
                            && harness_providers::capabilities::advertised_upper_effort(
                                levels, *effort,
                            ) == Some(ThinkingLevel::XHigh)))
            };
            let effort = requested
                .or_else(|| preferred.filter(supports))
                .or_else(|| Some(item.default_thinking).filter(supports))
                .or_else(|| levels.iter().copied().find(supports))
                .ok_or_else(|| format!("{model} 没有可用的普通档位"))?;
            if !supports(&effort) {
                return Err(format!(
                    "{model} 不支持普通模式档位 {}",
                    thinking_to_str(effort)
                ));
            }
            Ok(TierBindingTarget {
                provider_id: item.provider_id.clone(),
                model_id: item.model_id.clone(),
                default_thinking: effort,
            })
        };
        let resolve = || -> std::result::Result<_, String> {
            let main = if let Some(model) = &config.main_model {
                validate(model, config.main_effort, None)
            } else {
                let binding = router
                    .tier_bindings
                    .iter()
                    .find(|b| b.tier == router.baseline_tier)
                    .ok_or_else(|| "新会话默认档位未配置".to_owned())?;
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
            .map_err(|e| format!("主会话：{e}"))?;
            let child = match (config.subagent_model.as_deref(), config.subagent_effort) {
                (None, None) => Ok(main.clone()),
                (None, effort) => validate(
                    &format!("{}/{}", main.provider_id, main.model_id),
                    effort,
                    None,
                ),
                (Some(model), effort) => validate(model, effort, None),
            }
            .map_err(|e| format!("子代理：{e}"))?;
            Ok((main, child))
        };
        resolve().map_err(|reason| {
            self.makefun_failure(&reason);
            Error::rpc(-32019, "MAKEFUN_UNSUPPORTED_ROUTE")
        })
    }

    async fn launch_makefun(&self) -> Result<()> {
        let device = self.makefun_device()?;
        let config = settings(&self.store)?;
        let path = config.effective_root()?;
        let root = path.as_path();
        if !root.is_absolute() {
            return Err(Error::invalid());
        }
        std::fs::create_dir_all(root).map_err(|_| Error::rpc(-32603, "MAKEFUN_WORKSPACE"))?;
        let workspace = root.to_str().ok_or_else(Error::invalid)?;
        let canonical = Self::validate_explicit_workspace_dir(workspace)?;
        if !Path::new(&Self::display_workspace_path(&canonical)).eq(root) {
            return Err(Error::rpc(-32603, "MAKEFUN_WORKSPACE_REDIRECTED"));
        }
        let prompt_path = harness_tools::files::resolve_workspace_path(root, ".auto/prompt.md")
            .map_err(|_| Error::rpc(-32603, "MAKEFUN_PROMPT"))?;
        let prompt = match std::fs::read_to_string(prompt_path.abs) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DEFAULT_PROMPT.into(),
            Err(_) => return Err(Error::rpc(-32603, "MAKEFUN_PROMPT")),
        };
        let id = auth::random_secret()?;
        let stamp: String = self.store.read_with(|db| {
            Ok(db.query_row(
                "SELECT strftime('%Y%m%d-%H%M%f','now','localtime')",
                [],
                |r| r.get(0),
            )?)
        })?;
        let workspace = root.join(format!("{stamp}-{}", &id[..8]));
        std::fs::create_dir(&workspace).map_err(|_| Error::rpc(-32603, "MAKEFUN_WORKSPACE"))?;
        let session = self.create_with_origin(
            &device,
            json!({
                "command":command(format!("makefun-create-{id}")), "workspace_path":workspace,
                "policy_id":"auto_approve"
            }),
            Some(&config),
        )?;
        self.turn_send(
            &device,
            json!({
                "command":command(format!("makefun-send-{id}")), "session_id":session["session_id"],
                "content":[{"type":"text","text":prompt}]
            }),
        )
        .await?;
        Ok(())
    }

    // Reconstruct only a completed automatic opening, never a later conversation.
    fn recover_archives(&self) -> Result<Vec<(String, String)>> {
        let rows=self.store.read_with(|db| {
            let mut q=db.prepare("SELECT s.id,f.run_id,(SELECT m.payload_json FROM event m WHERE m.stream_id=s.id AND m.run_id=f.run_id AND m.type='message.finalized' AND json_extract(m.payload_json,'$.role')='assistant' ORDER BY m.seq DESC LIMIT 1)
            FROM session s JOIN event f ON f.stream_id=s.id AND f.type='run.finished'
            WHERE s.state='idle' AND json_extract(s.settings_json,'$.origin')='auto_makefun'
            AND json_extract(f.payload_json,'$.status')='succeeded' AND f.run_id IS NOT NULL
            AND f.seq=(SELECT min(seq) FROM event WHERE stream_id=s.id AND type='run.finished')
            AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=s.id AND type='session.changed' AND json_extract(payload_json,'$.patch.archived') IS NOT NULL)")?;
            let rows=q.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        Ok(rows
            .into_iter()
            .filter_map(|(sid, run, raw)| {
                let value: Value = serde_json::from_str(&raw?).ok()?;
                marker(&sessions::finalized_text(&self.store, &value)).then_some((sid, run))
            })
            .collect())
    }

    #[cfg(test)]
    async fn archive_makefun(&self, sid: String, run: String) -> Result<()> {
        self.archive_automation_session(sid, run).await
    }

    pub(crate) async fn run_makefun(&self, mut stop: tokio::sync::watch::Receiver<bool>) {
        let state = &self.registry.makefun;
        let mut target =
            next_hour(&self.store, auth::now_ms()).unwrap_or_else(|_| auth::now_ms() + 30_000);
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
                    if let Err(e) = result {
                        if e.message != "MAKEFUN_UNSUPPORTED_ROUTE" {
                            self.makefun_failure(e.message);
                        }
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
mod tests {
    use super::super::w11_review_tests::{command as cmd, Fixture};
    use super::*;

    async fn save(f: &Fixture, id: &str, enabled: bool, limit: u8) -> Result<Value> {
        f.service
            .features_set(
                &f.admin,
                cmd(
                    id,
                    json!({"scope":"machine",
            "auto_makefun":{"enabled":enabled,"limit":limit}}),
                ),
            )
            .await
    }
    fn create(f: &Fixture, id: &str) -> String {
        f.service
            .create_with_origin(
                &f.admin,
                cmd(
                    id,
                    json!({"workspace_id":"isolated", "policy_id":"auto_approve"}),
                ),
                Some(&Settings::default()),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .into()
    }

    #[test]
    fn legacy_settings_and_blank_root_use_harness_home() {
        let expected = std::path::absolute(crate::harness_home().unwrap().join("makefun")).unwrap();
        for raw in [
            json!({"enabled":false,"limit":3}),
            json!({"enabled":false,"limit":3,"root":null}),
            json!({"enabled":false,"limit":3,"root":"  "}),
        ] {
            let cfg = Settings::parse(&raw).unwrap();
            assert_eq!(cfg.root, None);
            assert_eq!(
                (
                    cfg.main_model.as_ref(),
                    cfg.main_effort,
                    cfg.subagent_model.as_ref(),
                    cfg.subagent_effort
                ),
                (None, None, None, None)
            );
            assert_eq!(cfg.effective_root().unwrap(), expected);
        }
        assert!(Settings::parse(&json!({"enabled":true,"limit":3,"root":"relative"})).is_err());
    }

    #[harness_fixture_test::test]
    async fn ordinary_default_uses_last_tier_but_never_persistent_or_ultra() {
        let f = Fixture::new();
        let previous = json!({"baseline_tier":"high","baseline_effort":"persistent","tier_auto":true,"effort_auto":true});
        let raw = previous.to_string();
        f.service.store.write_with(move |tx,_| {
            tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES('auto_selection:last',?1)",[raw])?;
            tx.execute("UPDATE tier_binding SET primary_model_id='two',default_thinking='low' WHERE tier='high' AND scope='machine'",[])?;
            Ok(())
        }).unwrap();
        let sid = create(&f, "ordinary");
        let event = &f.events(&sid, "session.created")[0];
        assert_eq!(event["backend"], "test");
        assert_eq!(event["model"], "two");
        assert_eq!(event["thinking"], "low");
        assert_eq!(event["ultra"], false);
        assert_eq!(
            event["auto_tier_selection"],
            json!({"baseline_tier":"high","baseline_effort":"low","tier_auto":false,"effort_auto":false})
        );
        assert_eq!(json!(auto_selection::last(&f.service.store)), previous);
        let runner = f.service.sessions.lock().unwrap()[&sid]
            .session_tool_runner
            .clone();
        let target = &runner.child_override.as_ref().unwrap().target;
        assert_eq!(target.model_id, "two");
        assert_eq!(target.default_thinking, ThinkingLevel::Low);
    }

    #[harness_fixture_test::test]
    async fn first_launch_uses_first_ready_tier_when_med_is_unavailable() {
        let f = Fixture::new();
        f.service.store.write_with(|tx,_| {
            tx.execute("UPDATE tier_binding SET primary_provider_id='unconfigured' WHERE tier='med' AND scope='machine'",[])?;
            Ok(())
        }).unwrap();
        let sid = create(&f, "fallback");
        assert_eq!(f.events(&sid, "session.created")[0]["baseline_tier"], "low");
    }

    fn register_claude_models(f: &Fixture) {
        f.service.registry.register(ProviderEntry {
            id: "anthropic".into(),
            kind: "anthropic".into(),
            base_url: String::new(),
            models: vec!["claude-opus-5-5".into(), "claude-haiku-5-5".into()],
            has_key: true,
            provider: Some(f.model.clone()),
        });
    }

    #[harness_fixture_test::test]
    async fn unsupported_routes_skip_before_session_creation_and_explain_why() {
        let f = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        register_claude_models(&f);
        for (id, patch, expected) in [
            (
                "haiku",
                json!({"main_model":"anthropic/claude-haiku-5-5","main_effort":"xhigh"}),
                "xhigh",
            ),
            (
                "persistent",
                json!({"main_effort":"persistent"}),
                "persistent",
            ),
            (
                "missing",
                json!({"main_model":"test/not-in-pool"}),
                "test/not-in-pool",
            ),
            (
                "child",
                json!({"subagent_model":"test/two","subagent_effort":"persistent"}),
                "子代理",
            ),
        ] {
            let mut cfg = json!({"enabled":true,"limit":2,"root":dir.path()});
            cfg.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            f.service
                .features_set(
                    &f.admin,
                    cmd(id, json!({"scope":"machine","auto_makefun":cfg})),
                )
                .await
                .map(|_| ())
                .expect_err("invalid settings must not be saved");
            assert_ne!(json!(settings(&f.service.store).unwrap()), cfg);
            // Simulate an older installation that already persisted an invalid route.
            let raw = json!({"auto_makefun":cfg,"makefun_owner":f.admin.id}).to_string();
            f.service.store.write_with(move |tx,_| {
                tx.execute("INSERT OR REPLACE INTO config_entry(scope,owner_id,revision,body_json) VALUES('machine','default',1,?1)",[raw])?; Ok(())
            }).unwrap();
            assert_eq!(
                f.service.launch_makefun().await.unwrap_err().message,
                "MAKEFUN_UNSUPPORTED_ROUTE"
            );
            let status = f.restart().features_get(json!({})).unwrap();
            assert!(status["auto_makefun"]["last_skip"]
                .as_str()
                .unwrap()
                .contains(expected));
            assert_eq!(
                f.service.session_list(json!({})).unwrap()["items"],
                json!([])
            );
        }
        assert!(f.model.requests.lock().unwrap().is_empty());
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configured_routes_reach_main_and_child_requests() {
        let f = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        register_claude_models(&f);
        let cfg = json!({"enabled":true,"limit":2,"root":dir.path(),"main_model":"anthropic/claude-opus-5-5","main_effort":"high",
            "subagent_model":"test/one","subagent_effort":"low"});
        f.service
            .features_set(
                &f.admin,
                cmd("explicit", json!({"scope":"machine","auto_makefun":cfg})),
            )
            .await
            .unwrap();
        let read = f.service.features_get(json!({})).unwrap();
        for field in [
            "main_model",
            "main_effort",
            "subagent_model",
            "subagent_effort",
        ] {
            assert_eq!(read["auto_makefun"][field], cfg[field]);
        }
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall{call_id:CallId::new("delegate"),name:"subagent".into(),
                input:json!({"task":"inspect the workspace","background":false,"model":"test/two","thinking":"high"})}],
            vec![ModelEvent::TextDelta{text:"child done".into()}],
            vec![ModelEvent::TextDelta{text:"main done".into()}],
        ]);
        f.service.launch_makefun().await.unwrap();
        let list = f.service.session_list(json!({})).unwrap();
        let sid = list["items"][0]["session_id"].as_str().unwrap();
        assert_eq!(f.finalized(sid).await["text"], "main done");
        let requests = f.model.requests.lock().unwrap();
        let receipt = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
        assert!(
            receipt.contains("test/one")
                && receipt.contains("thinking=low")
                && receipt.contains("context=fresh")
        );
        let main = &requests[0];
        assert_eq!(
            (
                main.provider_id.as_str(),
                main.model_id.as_str(),
                main.thinking
            ),
            ("anthropic", "claude-opus-5-5", ThinkingLevel::High)
        );
        let child = requests
            .iter()
            .find(|r| r.session_id.as_str() != sid)
            .unwrap();
        assert_eq!(
            (
                child.provider_id.as_str(),
                child.model_id.as_str(),
                child.thinking
            ),
            ("test", "one", ThinkingLevel::Low)
        );
    }

    #[harness_fixture_test::test]
    async fn custom_root_survives_restart_and_controls_workspace_and_prompt() {
        let f = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("custom workspace");
        std::fs::create_dir_all(root.join(".auto")).unwrap();
        std::fs::write(root.join(".auto/prompt.md"), "custom opening text").unwrap();
        let cfg = json!({"enabled": true, "limit": 2, "root":root});
        f.service
            .features_set(
                &f.admin,
                cmd("custom", json!({"scope":"machine","auto_makefun":cfg})),
            )
            .await
            .unwrap();
        let state = f
            .restart()
            .features_get(json!({"scope":"machine"}))
            .unwrap();
        assert_eq!(state["auto_makefun"]["root"], json!(root));
        assert_eq!(state["auto_makefun"]["effective_root"], json!(root));
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta { text: "ok".into() }]);
        f.service.launch_makefun().await.unwrap();
        let list = f.service.session_list(json!({})).unwrap();
        let row = &list["items"][0];
        assert_eq!(
            std::fs::canonicalize(row["workspace_path"].as_str().unwrap())
                .unwrap()
                .parent()
                .unwrap(),
            std::fs::canonicalize(&root).unwrap()
        );
        let sid = row["session_id"].as_str().unwrap();
        f.finalized(sid).await;
        assert_eq!(
            f.events(sid, "input.enqueued")[0]["text"],
            "custom opening text"
        );
        save(&f, "clear", false, 2).await.unwrap();
        assert_eq!(
            settings(&f.service.store)
                .unwrap()
                .effective_root()
                .unwrap(),
            Settings::default().effective_root().unwrap()
        );
    }

    #[harness_fixture_test::test]
    async fn hourly_enable_restart_and_missed_hours() {
        let f = Fixture::new();
        let rt = &f.service;
        let now = auth::now_ms();
        let boundary = next_hour(&rt.store, now).unwrap();
        assert!(now < boundary && boundary <= now + HOUR);
        assert_eq!(next_hour(&rt.store, boundary - 1).unwrap(), boundary);
        assert!(!due(boundary - 1, boundary));
        assert!(due(boundary + 25, boundary));
        assert!(!due(boundary + HOUR * 3, boundary));
        assert_eq!(
            settings(&rt.store).unwrap(),
            Settings {
                enabled: false,
                limit: 3,
                root: None,
                ..Settings::default()
            }
        );
        assert!(!rt.claim_makefun(now, true).unwrap());
        for n in [0, 11] {
            assert!(save(&f, &format!("bad-{n}"), true, n).await.is_err());
        }
        save(&f, "enable", true, 10).await.unwrap();
        assert!(rt.claim_makefun(now, false).unwrap());
        let restarted = f.restart();
        assert_eq!(
            json!(settings(&restarted.store).unwrap()),
            json!({"enabled":true,"limit":10})
        );
        let status = restarted.features_get(json!({})).unwrap();
        assert!(status["auto_makefun"]["next_hour_ms"].as_i64().unwrap() > now);
        assert_eq!(status["auto_makefun"]["running"], 0);
        assert!(!restarted.claim_makefun(now, false).unwrap());
        save(&f, "limit", true, 2).await.unwrap();
        assert!(!rt.claim_makefun(now, false).unwrap());
        assert!(!restarted
            .claim_makefun(boundary + 2 * HOUR + 1000, false)
            .unwrap());
        assert!(rt.claim_makefun(boundary + 3 * HOUR, true).unwrap());
        assert!(!restarted.claim_makefun(boundary + 3 * HOUR, true).unwrap());
        save(&f, "off", false, 1).await.unwrap();
        assert!(!rt.claim_makefun(boundary + 4 * HOUR, true).unwrap());
        save(&f, "on", true, 1).await.unwrap();
        assert!(rt.claim_makefun(boundary + 4 * HOUR, false).unwrap());
    }

    #[harness_fixture_test::test]
    async fn count_active_roots_only_and_consume_full_slot() {
        let f = Fixture::new();
        save(&f, "enable", true, 2).await.unwrap();
        let a = create(&f, "a");
        let b = create(&f, "b");
        let other = f.create();
        let rt = &f.service;
        rt.store.write_with(move |tx,_| {
            for sid in [a,other] {
                tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                  VALUES (?1,?1,1,'med','test','one','medium','running','{}','{}',1)",[sid])?;
            }
            Ok(())
        }).unwrap();
        let now = auth::now_ms();
        assert!(
            rt.claim_makefun(now, false).unwrap(),
            "one running automatic session leaves room"
        );
        let pending = turns::PendingSubmission::new(rt.pending_submissions.clone(), b);
        assert!(!rt.claim_makefun(now + HOUR, true).unwrap());
        drop(pending);
        assert!(
            !rt.claim_makefun(now + HOUR, true).unwrap(),
            "full slot is not retried"
        );
        assert!(rt.claim_makefun(now + 2 * HOUR, true).unwrap());
    }

    #[test]
    fn exact_marker_lines() {
        for text in [
            "[auto-makefun:none]",
            "报告\r\n  [auto-makefun:done] \r\n尾注",
        ] {
            assert!(marker(text));
        }
        for text in [
            "",
            "[auto-makefun:other]",
            "例：[auto-makefun:none]",
            "[auto-makefun:done]!",
        ] {
            assert!(!marker(text));
        }
    }

    #[harness_fixture_test::test]
    async fn archive_only_internal_origin_and_show_in_directory() {
        let f = Fixture::new();
        save(&f, "configure", false, 3).await.unwrap();
        let auto = create(&f, "auto");
        let manual = f
            .service
            .session_create(
                &f.admin,
                cmd(
                    "user",
                    json!({"workspace_id":"isolated","origin":"auto_makefun"}),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let directory = f.service.session_list(json!({})).unwrap();
        assert!(directory["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session_id"] == auto && s["origin"] == "auto_makefun"));
        for sid in [&manual, &auto] {
            f.service
                .archive_makefun(sid.clone(), format!("run-{sid}"))
                .await
                .unwrap();
            assert_eq!(
                sessions::is_archived(&f.service.store, sid).unwrap(),
                false // neither session has a completed automatic opening
            );
        }
    }

    #[harness_fixture_test::test]
    async fn recovery_only_archives_unattended_automatic_openings() {
        let f = Fixture::new();
        save(&f, "configure", false, 3).await.unwrap();
        let sid = create(&f, "auto");
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta {
                text: "[auto-makefun:none]".into(),
            }]);
        f.service.turn_send(&f.admin,cmd("makefun-send-start",json!({"session_id":sid,"content":[{"type":"text","text":"start"}],"skip_prefetch":true}))).await.unwrap();
        f.finalized(&sid).await;
        let recovered = f.restart().recover_archives().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].0, sid);
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta {
                text: "[auto-makefun:done]".into(),
            }]);
        f.service.turn_send(&f.admin,cmd("human",json!({"session_id":sid,"content":[{"type":"text","text":"go on"}],"skip_prefetch":true}))).await.unwrap();
        f.service
            .archive_makefun(sid.clone(), recovered[0].1.clone())
            .await
            .unwrap();
        assert!(!sessions::is_archived(&f.service.store, &sid).unwrap());
    }

    #[harness_fixture_test::test]
    async fn successful_reply_reaches_archive_worker_even_after_disable() {
        let f = Fixture::new();
        save(&f, "configure", false, 3).await.unwrap();
        let sid = create(&f, "auto");
        let service = f.service.clone();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(async move {
            service.run_makefun(rx).await;
        });
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta {
                text: "报告\n[auto-makefun:done]".into(),
            }]);
        f.service.turn_send(&f.admin,cmd("makefun-send-turn",json!({"session_id":sid,"content":[{"type":"text","text":"test"}],"skip_prefetch":true}))).await.unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !sessions::is_archived(&f.service.store, &sid).unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        stop.send(true).unwrap();
        worker.await.unwrap();
    }

    #[harness_fixture_test::test]
    async fn third_child_waits_and_non_automatic_sessions_are_unlimited() {
        let f = Fixture::new();
        let auto = create(&f, "auto");
        let other = f.create();
        let slots = {
            let live = f.service.sessions.lock().unwrap();
            assert!(live[&other].session_tool_runner.child_slots.is_none());
            live[&auto].session_tool_runner.child_slots.clone().unwrap()
        };
        let first = slots.try_acquire().unwrap();
        let _second = slots.try_acquire().unwrap();
        let third = slots.acquire();
        tokio::pin!(third);
        assert!(futures_util::poll!(&mut third).is_pending());
        drop(first);
        assert!(futures_util::poll!(&mut third).is_ready());
    }
}
