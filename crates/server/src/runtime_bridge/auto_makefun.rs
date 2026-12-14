//! Machine automation; only the scheduler can tag a new root session.
use super::*;
use tokio::sync::{Notify, Semaphore};

const DEFAULT_PROMPT: &str = "请寻找适合参加的 make.fun 比赛，在当前工作区内完成任务。没有合适的比赛时单独一行回复 [auto-makefun:none]；完成时单独一行回复 [auto-makefun:done]。";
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

#[derive(Default)]
pub(super) struct Automation {
    pub wake: Notify,
    pub last_skip: Mutex<Option<String>>,
    archives: Mutex<Vec<(String, String)>>,
}

pub(super) fn configure_runner(runner: &mut SessionToolRunner, settings: &str) -> Result<()> {
    let value: Value = serde_json::from_str(settings)?;
    if value["origin"] == "auto_makefun" {
        runner.child_slots = Some(Arc::new(Semaphore::new(2)));
        runner.makefun_child = serde_json::from_value(value["makefun_child"].clone())?;
    }
    Ok(())
}

fn marker(text: &str) -> bool {
    text.lines()
        .any(|line| matches!(line.trim(), "[auto-makefun:none]" | "[auto-makefun:done]"))
}

impl Automation {
    // Notification workers do not own the service (that would form an actor cycle).
    pub fn queue_archive(&self, sid: &str, outcome: &harness_runtime::TurnOutcome) {
        if outcome.status == RunStatus::Succeeded && marker(&outcome.assistant_text) {
            self.archives
                .lock()
                .unwrap()
                .push((sid.into(), outcome.run_id.to_string()));
            self.wake.notify_one();
        }
    }
}

fn command(id: String) -> Value {
    json!({"id":id, "created_at_ms":auth::now_ms()})
}

// Compute a local wall-clock boundary, including zones with fractional UTC offsets.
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

fn due(now: i64, target: i64) -> bool {
    (0..5000).contains(&(now - target))
}

impl RuntimeService {
    // Attribute internal commands to the managing device that configured automation.
    // Never turn a settings change into a root grant or store a device token.
    fn makefun_device(&self) -> Result<Device> {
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
            let claimed = tx.execute("UPDATE meta SET value_json=CAST(?1 AS TEXT) WHERE key='makefun:slot'
                AND (value_json='-1' OR (?2 AND CAST(value_json AS INTEGER) < ?1))", (slot,hourly))?;
            if claimed == 0 { return Ok(false); }
            let mut stmt = tx.prepare("SELECT s.id, EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id
                AND r.state IN ('starting','running','gated','stopping')) FROM session s
                WHERE s.parent_session_id IS NULL AND s.state NOT IN ('archived','deleted')
                AND json_extract(s.settings_json,'$.origin')='auto_makefun'")?;
            let mut rows = stmt.query([])?;
            let pending = pending.lock().unwrap();
            let mut running = 0;
            while let Some(row) = rows.next()? {
                if row.get::<_,bool>(1)? || pending.contains_key(&row.get::<_,String>(0)?) {
                    running += 1;
                    if running >= cfg.limit { return Ok(false); }
                }
            }
            Ok(true)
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
            eprintln!("make.fun skipped: {reason}");
            *registry.makefun.last_skip.lock().unwrap() = Some(reason);
            Error::rpc(-32007, "MAKEFUN_UNSUPPORTED_ROUTE")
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
        *self.registry.makefun.last_skip.lock().unwrap() = None;
        Ok(())
    }

    async fn archive_makefun(&self, sid: String, run: String) -> Result<()> {
        let key = sid.clone();
        let seq: Option<i64> = self.store.read_with(move |db| {
            Ok(db.query_row(
                "SELECT (SELECT st.last_seq FROM stream st JOIN session s ON st.id=s.id
             WHERE s.id=?1 AND s.state NOT IN ('archived','deleted') AND s.parent_session_id IS NULL
             AND json_extract(s.settings_json,'$.origin')='auto_makefun')",
                [key],
                |r| r.get(0),
            )?)
        })?;
        if let Some(seq) = seq {
            let device = self.makefun_device()?;
            self.session_archive(
                &device,
                json!({"session_id":sid,"expected_seq":seq.to_string(),
                "archived":true,"command":command(format!("makefun-archive-{run}"))}),
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn run_makefun(&self, mut stop: tokio::sync::watch::Receiver<bool>) {
        let state = &self.registry.makefun;
        let mut target =
            next_hour(&self.store, auth::now_ms()).unwrap_or_else(|_| auth::now_ms() + 30_000);
        let mut check = true;
        loop {
            let now = auth::now_ms();
            let hourly = due(now, target);
            if now >= target || target - now > HOUR {
                target = next_hour(&self.store, now).unwrap_or(now + 30_000);
            }
            if !self.hot_drain.load(Ordering::Acquire) && !*stop.borrow() && (check || hourly) {
                let archives = std::mem::take(&mut *state.archives.lock().unwrap());
                for (sid, run) in archives {
                    if let Err(e) = self.archive_makefun(sid, run).await {
                        eprintln!("make.fun archive: {e}");
                    }
                }
                let result = async {
                    if self.claim_makefun(now, hourly)? {
                        self.launch_makefun().await?;
                    }
                    Ok::<_, Error>(())
                }
                .await;
                if let Err(e) = result {
                    eprintln!("make.fun schedule: {e}");
                }
                check = false;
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
        let target = runner.makefun_child.as_ref().unwrap();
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
                .unwrap();
            assert_eq!(
                f.service.launch_makefun().await.unwrap_err().message,
                "MAKEFUN_UNSUPPORTED_ROUTE"
            );
            let status = f.service.features_get(json!({})).unwrap();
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
            std::fs::canonicalize(row["workspace_path"].as_str().unwrap()).unwrap(),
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
            restarted.features_get(json!({})).unwrap()["auto_makefun"],
            json!({"enabled":true,"limit":10,"effective_root":Settings::default().effective_root().unwrap()})
        );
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
                sid == &auto
            );
        }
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
        f.service.turn_send(&f.admin,cmd("turn",json!({"session_id":sid,"content":[{"type":"text","text":"test"}],"skip_prefetch":true}))).await.unwrap();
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
