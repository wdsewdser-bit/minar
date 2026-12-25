//! Workspace resolution and reconstruction of per-session actors.

use super::*;
use rusqlite::OptionalExtension;

/// The number of the next run of a session. A run is called `<session>-run-<number>`; one from before that naming counts
/// as the first.
pub(super) fn next_run_seq(store: &Store, sid: &str) -> Result<u64> {
    let prefix = format!("{sid}-run-");
    let last = store.read_with(|c| {
        let mut runs = c.prepare_cached("SELECT id FROM run WHERE session_id = ?1")?;
        let mut last = 0_u64;
        for id in runs.query_map([sid], |row| row.get::<_, String>(0))? {
            let number = id?.strip_prefix(&prefix).map_or(Some(1), |number| number.parse().ok());
            last = last.max(number.unwrap_or(0));
        }
        Ok(last)
    })?;
    Ok(last + 1)
}

impl RuntimeService {
    pub(super) fn display_workspace_path(path: &Path) -> String {
        let s = path.to_string_lossy();
        #[cfg(windows)]
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            if !stripped.starts_with("UNC\\") {
                return stripped.to_owned();
            }
        }
        s.into_owned()
    }

    /// Validate and resolve an explicit working directory. A directory that does not exist is never created.
    pub(super) fn validate_explicit_workspace_dir(raw: &str) -> Result<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
        }
        let raw_path = Path::new(trimmed);
        if raw_path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
        }
        let canonical = std::fs::canonicalize(raw_path).map_err(|_| Error::rpc(-32602, "WORKSPACE_PATH_INVALID"))?;
        if !canonical.is_dir() {
            return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
        }
        Ok(canonical)
    }

    /// Validate and canonicalize workspace path so tool sandbox boundaries are strictly enforced.
    pub(super) fn resolve_workspace_path(&self, workspace_id: &str) -> Result<PathBuf> {
        if workspace_id.trim().is_empty() || workspace_id.contains('\0') {
            return Err(Error::invalid());
        }
        let sid_owned = workspace_id.to_owned();
        if let Some(existing_path) = self.store.read_with(move |c| {
            let mut q = c.prepare("SELECT path_display FROM workspace WHERE id=?1")?;
            let mut r = q.query([&sid_owned])?;
            Ok(if let Some(row) = r.next()? { Some(row.get::<_, String>(0)?) } else { None })
        })? {
            let p = PathBuf::from(&existing_path);
            let canonical = std::fs::canonicalize(&p).map_err(|_| Error::rpc(-32602, "WORKSPACE_PATH_INVALID"))?;
            if !canonical.is_dir() {
                return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
            }
            return Ok(canonical);
        }

        let looks_like_fs_path = workspace_id.contains('/')
            || workspace_id.contains('\\')
            || workspace_id.contains(':')
            || workspace_id.starts_with('.');

        if looks_like_fs_path {
            Self::validate_explicit_workspace_dir(workspace_id)
        } else {
            let raw_path = Path::new(workspace_id);
            if raw_path.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err(Error::invalid());
            }
            // Map symbolic workspace slug to an isolated directory under data_dir/workspaces.
            let isolated = self.workspaces_base_dir.join(workspace_id);
            std::fs::create_dir_all(&isolated).map_err(|_| Error::internal())?;
            let canonical = std::fs::canonicalize(&isolated).map_err(|_| Error::internal())?;
            Ok(canonical)
        }
    }

    /// Keep an existing explicit selection usable even if hidden/deleted. This private actor-only
    /// placeholder is never advertised; validation rejects a deleted provider before sending.
    pub(super) fn keep_selected_model(&self, selector: &harness_types::ModelSelector, pool: &mut Vec<ModelPoolItem>) {
        let Some((provider, model)) = selector.explicit_model.as_deref().and_then(|m| m.split_once('/')) else {
            return;
        };
        if !pool.iter().any(|m| m.provider_id.as_str() == provider && m.model_id == model)
            && (self.registry.provider_deleted(provider) || !self.registry.model_enabled(provider, model))
        {
            pool.push(ModelPoolItem {
                provider_id: ProviderId::new(provider),
                model_id: model.into(),
                alias: format!("{provider}/{model}"),
                default_thinking: selector.thinking.unwrap_or(ThinkingLevel::Medium),
                supports_vision: false,
                context_window: 0,
                max_output_tokens: 0,
            });
        }
    }

    /// The session's handle, only while its actor is running.
    pub(super) fn live_handle(&self, session_id: &str) -> Option<SessionActorHandle> {
        self.sessions
            .lock()
            .expect("sessions")
            .get(session_id)
            .map(|s| s.handle.clone())
            .filter(|handle| !handle.is_closed())
    }

    /// The actor ended by itself while its session is still listed.
    pub(super) fn actor_exited(&self, session_id: &str) -> bool {
        self.sessions.lock().expect("sessions").get(session_id).is_some_and(|s| s.handle.is_closed())
    }

    pub(super) fn ensure_session(&self, session_id: &str) -> Result<SessionActorHandle> {
        if let Some(handle) = self.live_handle(session_id) {
            return Ok(handle);
        }
        // Initialisation (history replay, sequence recovery, spawn) is serialised per session only;
        // the global map lock is held just to look up and publish.
        let init_lock =
            Arc::clone(self.session_init_locks.lock().expect("init locks").entry(session_id.to_owned()).or_default());
        let init = init_lock.lock().expect("session init");
        if let Some(handle) = self.live_handle(session_id) {
            return Ok(handle);
        }
        // The actor ended by itself: close the run it left open, rebuild from the store, then requeue its inputs.
        let mut queued = Vec::new();
        if self.actor_exited(session_id) {
            // Its supervisor may still be writing the same terminal event.
            if self.pending_submissions.lock().expect("pending").contains_key(session_id) {
                return Err(Error::rpc(-32006, "SESSION_BUSY"));
            }
            self.recover_interrupted(
                Some(session_id),
                "The session was interrupted unexpectedly; it can be tried again",
            )?;
            queued = self.pending_inputs(Some(session_id))?;
        }
        let handle = self.start_session(session_id)?;
        // Requeueing an input enters this function again.
        drop(init);
        self.schedule_pending_inputs(queued);
        Ok(handle)
    }

    /// Rebuild every session whose actor ended by itself.
    pub(super) fn rebuild_exited_sessions(&self) {
        let exited: Vec<String> = self
            .sessions
            .lock()
            .expect("sessions")
            .iter()
            .filter(|(_, s)| s.handle.is_closed())
            .map(|(id, _)| id.clone())
            .collect();
        for sid in exited {
            if let Err(error) = self.ensure_session(&sid) {
                eprintln!("could not rebuild session {sid} after its actor exited: {error}");
            }
        }
    }

    /// Only ensure_session calls this, holding the session's init lock.
    fn start_session(&self, session_id: &str) -> Result<SessionActorHandle> {
        let stored = self.stored_session(session_id)?;
        let job_wake = Arc::new(tokio::sync::Notify::new());
        let (idle_wake_tx, idle_wake_rx) = tokio::sync::mpsc::channel(1);
        let (busy_wake_tx, busy_wake_rx) = tokio::sync::mpsc::channel(1);
        let cfg = self
            .actor_config(session_id, &stored)?
            .with_job_wake(Arc::clone(&job_wake))
            .with_idle_wake_tx(idle_wake_tx)
            .with_busy_wake_tx(busy_wake_tx);
        let provider = initial_provider(&cfg)?;

        let features = Arc::new(Mutex::new(stored.features.clone()));
        let policy_id = Arc::new(Mutex::new(stored.policy_id.clone()));
        let observations = crate::prefetch_outcome::TurnObservations::default();
        let mut runner = self.session_runner(session_id, &stored, &features, &policy_id)?;
        runner.set_job_wake_notify(Arc::clone(&job_wake));
        runner.attach_observations(observations.clone());
        let runner = Arc::new(runner);
        self.offer_tools(session_id, &stored, &runner)?;

        let backend = Arc::new(SessionBackend {
            registry: Arc::clone(&self.registry),
            session_id: session_id.to_owned(),
            provider: Mutex::new(provider),
            api_child: runner.api_child.clone(),
            observations: observations.clone(),
        });
        let handle = SessionActorHandle::spawn(cfg, backend, Arc::clone(&runner)).map_err(|_| Error::internal())?;
        self.registry.bridge_mcp().attach_actor(session_id, &handle);
        let job_notifications = job_notifications::NotificationWorker::spawn(
            self,
            session_id.to_owned(),
            handle.clone(),
            runner.jobs.clone(),
            Arc::clone(&features),
            idle_wake_rx,
            busy_wake_rx,
        );
        let replaced = self.sessions.lock().expect("sessions").insert(
            session_id.to_owned(),
            ActiveSessionState {
                handle: handle.clone(),
                workspace_id: stored.workspace_id,
                workspace_root: stored.workspace_root,
                features,
                policy_id,
                session_tool_runner: runner,
                observations,
                _job_notifications: job_notifications,
            },
        );
        drop(replaced); // Released after the map lock.
        if self.store.list_undelivered_job_notifications(Some(session_id)).is_ok_and(|list| !list.is_empty()) {
            job_wake.notify_one();
        }
        Ok(handle)
    }

    pub(super) fn stored_session(&self, session_id: &str) -> Result<StoredSession> {
        let row = self.store.read_with(|c| {
            c.query_row(
                "SELECT s.workspace_id, w.path_display, s.baseline_tier, s.features_json, s.policy_json, s.parent_session_id, s.settings_json
                 FROM session s JOIN workspace w ON w.id = s.workspace_id
                 WHERE s.id=?1 AND s.state<>'deleted'",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })?;
        let (workspace_id, path, tier, features, policy, parent, settings_json) = row.ok_or_else(Error::not_found)?;
        if parent.is_some() && self.pending_submissions.lock().expect("pending").contains_key(session_id) {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        let baseline_tier = parse_tier(&tier)?;
        let mut features: HarnessFeatures = serde_json::from_str(&features)?;
        let child = parent.map(|parent| Ok::<_, Error>((parent, api_child_settings(&settings_json)?))).transpose()?;
        if let Some((_, settings)) = &child {
            settings.restrict(&mut features);
        }
        let policy: Value = serde_json::from_str(&policy)?;
        Ok(StoredSession {
            workspace_id,
            workspace_root: std::fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(&path)),
            baseline_tier,
            features,
            policy_id: policy["policy_id"].as_str().unwrap_or("default").to_owned(),
            settings_json,
            child,
        })
    }

    fn actor_config(&self, session_id: &str, stored: &StoredSession) -> Result<SessionActorConfig> {
        let mut router_config = self.load_tier_config(session_id, stored.baseline_tier, Some(&stored.workspace_id))?;
        let selector = self.session_selector(session_id, stored.baseline_tier)?;
        self.keep_selected_model(&selector, &mut router_config.enabled_pool);
        let id = SessionId::new(session_id);
        let mut cfg = SessionActorConfig::new(id.clone(), stored.features.clone(), router_config)
            .with_initial_run_seq(next_run_seq(&self.store, session_id)?)
            .with_clock(Arc::clone(&self.registry.clock))
            .with_store(Arc::new(self.store.clone()))
            .with_workspace(WorkspaceId::new(&stored.workspace_id), stored.workspace_root.clone())
            .with_context_config(ContextAssemblyConfig::default())
            .with_reconstructed_context(
                reconstruct_session_context_from_events(&self.store, &id).map_err(runtime_rpc_error)?,
            );
        cfg.auto_retry_safety_block = true;
        if let Some((_, settings)) = &stored.child {
            let explicit = selector.explicit_model.as_deref().and_then(|model| model.split_once('/'));
            let (provider, model) = explicit.ok_or_else(Error::invalid)?;
            let window = self.registry.resolve_context_window(provider, model).tokens;
            cfg = cfg.with_context_config(settings.context(window)).with_in_turn_rollovers(
                settings.max_rollovers,
                None,
                settings.schema(&stored.features),
            );
        }
        cfg.initial_baseline = Some(selector);
        Ok(cfg)
    }

    fn session_runner(
        &self,
        session_id: &str,
        stored: &StoredSession,
        features: &Arc<Mutex<HarnessFeatures>>,
        policy_id: &Arc<Mutex<String>>,
    ) -> Result<SessionToolRunner> {
        let mut runner = SessionToolRunner::new(
            session_id.to_owned(),
            stored.workspace_id.clone(),
            stored.workspace_root.clone(),
            self.store.clone(),
            Arc::clone(features),
            Arc::clone(policy_id),
            self.dispatcher.clone(),
            Arc::clone(&self.permissions),
        );
        self.registry.configure_keeper_tool_runner(&mut runner);
        self.registry.configure_keeper_bash(&runner);
        runner.jobs.attach_hot_drain(harness_tools::HotDrainSignal {
            flag: Arc::clone(&self.hot_drain),
            started: Arc::clone(&self.hot_drain_started),
        });
        runner.window_server = Arc::downgrade(&self.registry.bridge_mcp());
        runner.subagent_registry = Some(Arc::downgrade(&self.registry));
        automation::configure_runner(&mut runner, &stored.settings_json)?;
        if let Some((parent, settings)) = &stored.child {
            settings.apply_runner(&mut runner, parent.clone());
            runner.api_child = Some(Arc::new(subagent::api::Execution::default()));
        } else {
            runner.attach_mcp_host(Arc::clone(&self.registry.mcp_host));
        }
        Ok(runner)
    }

    /// Give the session its place on the MCP server, where the command line agents call its tools.
    fn offer_tools(&self, session_id: &str, stored: &StoredSession, runner: &Arc<SessionToolRunner>) -> Result<()> {
        let mcp = self.registry.bridge_mcp();
        let features = &stored.features;
        mcp.register_session(session_id, stored.workspace_root.clone(), Arc::clone(runner) as Arc<dyn ToolRunner>)?;
        mcp.update_access(session_id, |access| {
            access.browser_enabled = features.enable_browser;
            access.subagents_off = !features.enable_subagents;
            access.skeletal_handoff = features.enable_skeletal_handoff;
            access.keeper_bash_enabled = runner.keeper_bash_enabled.load(Ordering::Acquire);
            if stored.child.is_some() {
                access.disable_subagent = true;
                access.is_subagent = true;
            }
        });
        Ok(())
    }
}

/// What the actor of a session is built from, as it is stored.
pub(super) struct StoredSession {
    pub(super) workspace_id: String,
    pub(super) workspace_root: PathBuf,
    baseline_tier: Tier,
    /// Already restricted for a child.
    features: HarnessFeatures,
    policy_id: String,
    settings_json: String,
    /// The parent session and the limits of a child.
    pub(super) child: Option<(String, subagent::api::ChildSettings)>,
}

/// The settings of a child that is opened as a session: for its processes after a hot switch, as the lead of a member, or
/// for what the page shows of it. That needs an actor of its own, and a child whose program calls the tools itself has
/// none. The user writes to no child on any channel: `sessions::is_child_session` refuses that before.
fn api_child_settings(settings_json: &str) -> Result<subagent::api::ChildSettings> {
    let settings: Value = serde_json::from_str(settings_json)?;
    let private = || Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION");
    let child = settings.get("api_child").filter(|child| !child.is_null()).ok_or_else(private)?;
    let child: subagent::api::ChildSettings = serde_json::from_value(child.clone())?;
    if child.calls_tools_itself() {
        return Err(private());
    }
    Ok(child)
}

/// The provider an actor starts with. Capabilities are queried before the first request after a restart, so this
/// goes by the same stored selection as the actor, not by the tier's primary.
fn initial_provider(cfg: &SessionActorConfig) -> Result<String> {
    let mut route = TierRouter::new(cfg.router_config.clone()).map_err(|_| Error::internal())?;
    if let Some(selector) = cfg.initial_baseline.clone() {
        route
            .update_baseline(selector)
            .map_err(|_| Error::rpc(-32019, "The model is not available; choose another one"))?;
    }
    Ok(route.baseline().provider_id.to_string())
}

#[cfg(test)]
mod init_tests {
    use crate::runtime_bridge::test_support::{command, Fixture};
    use std::sync::mpsc;
    use std::time::Duration;

    // A slow cold start (history replay) of one session must not stop another session from opening.
    #[expect(clippy::await_holding_lock, reason = "the held lock stands in for the slow session")]
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_session_open_does_not_block_other_sessions() {
        let f = Fixture::new();
        let slow = f.create();
        let other = f
            .service
            .session_create(&f.admin, command("create-other", serde_json::json!({"workspace_id": "isolated"})))
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(slow, other);
        // Drop the live actors so both sessions take the real cold-start path.
        for sid in [&slow, &other] {
            f.service.sessions.lock().unwrap().remove(sid);
        }
        let slow_lock = f.service.session_init_locks.lock().unwrap().entry(slow.clone()).or_default().clone();
        let held = slow_lock.lock().unwrap(); // stands in for the replay of a huge history
        let (tx, rx) = mpsc::channel();
        let (service, slow_id) = (f.service.clone(), slow.clone());
        let opener = tokio::task::spawn_blocking(move || {
            let r = service.ensure_session(&slow_id).is_ok();
            tx.send(r).unwrap();
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(rx.try_recv().is_err(), "the slow session must still be opening");
        let (service, other_id) = (f.service.clone(), other.clone());
        let started = std::time::Instant::now();
        let second = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::task::spawn_blocking(move || service.ensure_session(&other_id).is_ok()),
        )
        .await
        .expect("other session must not wait for the slow one")
        .unwrap();
        assert!(second, "another session opens while the first one is mid-replay");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(rx.try_recv().is_err(), "the slow session is still blocked");
        drop(held);
        assert!(rx.recv_timeout(Duration::from_secs(30)).expect("slow session finishes once released"));
        opener.await.unwrap();
    }
}
