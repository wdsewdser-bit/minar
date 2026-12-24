//! Workspace resolution and reconstruction of per-session actors.

use super::*;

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

    /// 校验并解析显式工作目录路径（绝不自动创建不存在的目录）。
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

    /// 校验并解析工作区路径，确保沙箱根目录合法（拒绝越界、非法或不存在的显式路径）。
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
            // 符号工作区 ID 映射到数据目录下的独立隔离目录，防止暴露进程 cwd
            // Map symbolic workspace slug to an isolated directory under data_dir/workspaces.
            let isolated = self.workspaces_base_dir.join(workspace_id);
            std::fs::create_dir_all(&isolated).map_err(|_| Error::internal())?;
            let canonical = std::fs::canonicalize(&isolated).map_err(|_| Error::internal())?;
            Ok(canonical)
        }
    }

    fn next_run_seq_for_session(&self, session_id: &str) -> Result<u64> {
        let sid = session_id.to_owned();
        let prefix = format!("{sid}-run-");
        let max_seq: u64 = self.store.read_with(move |c| {
            let mut q = c.prepare_cached("SELECT id FROM run WHERE session_id = ?1")?;
            let mut rows = q.query([&sid])?;
            let mut max_n: u64 = 0;
            while let Some(r) = rows.next()? {
                let rid: String = r.get(0)?;
                if let Some(rest) = rid.strip_prefix(&prefix) {
                    if let Ok(n) = rest.parse::<u64>() {
                        max_n = max_n.max(n);
                    }
                } else {
                    max_n = max_n.max(1);
                }
            }
            Ok(max_n)
        })?;
        Ok(max_seq + 1)
    }

    /// 会话选过的模型即使后来被隐藏或删除，也留在它自己的模型池里。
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

    /// 执行体还在运行时才返回句柄 / The session's handle, only while its actor is running.
    pub(super) fn live_handle(&self, session_id: &str) -> Option<SessionActorHandle> {
        self.sessions
            .lock()
            .expect("sessions")
            .get(session_id)
            .map(|s| s.handle.clone())
            .filter(|handle| !handle.is_closed())
    }

    /// 执行体因写库失败等原因自己退出，会话还留在表里 / The actor ended by itself while its session is still listed.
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
        // 执行体自己退出过：先给它没写完的回合补上结束记录，再按库里的内容重建，并接上当时排队的输入。
        // The actor ended by itself: close the run it left open, rebuild from the store, then requeue its inputs.
        let mut queued = Vec::new();
        if self.actor_exited(session_id) {
            // 上一回合的收尾可能还在写库，现在补记录会写出两份 / Its supervisor may still be writing the same terminal event.
            if self.pending_submissions.lock().expect("pending").contains_key(session_id) {
                return Err(Error::rpc(-32006, "SESSION_BUSY"));
            }
            self.recover_interrupted(Some(session_id), "会话意外中断，可重试")?;
            queued = self.pending_inputs(Some(session_id))?;
        }
        let handle = self.start_session(session_id)?;
        // 接回输入时会再次进入本函数 / Requeueing an input enters this function again.
        drop(init);
        self.schedule_pending_inputs(queued);
        Ok(handle)
    }

    /// 重建所有执行体已退出的会话 / Rebuild every session whose actor ended by itself.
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

    /// 只由 ensure_session 在持有该会话的初始化锁时调用 / Only ensure_session calls this, holding the session's init lock.
    fn start_session(&self, session_id: &str) -> Result<SessionActorHandle> {
        let row = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT s.workspace_id, w.path_display, s.baseline_tier, s.features_json, s.policy_json, s.parent_session_id, s.settings_json
                 FROM session s JOIN workspace w ON w.id = s.workspace_id
                 WHERE s.id=?1 AND s.state<>'deleted'",
            )?;
            let mut r = q.query([session_id])?;
            Ok(if let Some(row) = r.next()? {
                Some((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?, row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?, row.get::<_, String>(6)?))
            } else {
                None
            })
        })?;
        let (workspace_id, ws_path, tier_s, features_s, policy_s, parent_id, settings_s) =
            row.ok_or_else(Error::not_found)?;
        if parent_id.is_some() && self.pending_submissions.lock().expect("pending").contains_key(session_id) {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        let baseline_tier = parse_tier(&tier_s)?;
        let mut features: HarnessFeatures = serde_json::from_str(&features_s)?;
        let child_settings = if parent_id.is_some() {
            let settings: Value = serde_json::from_str(&settings_s)?;
            match settings.get("api_child") {
                Some(v) if !v.is_null() => {
                    let settings = serde_json::from_value::<subagent::api::ChildSettings>(v.clone())?;
                    if settings.native_claude {
                        return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
                    }
                    Some(settings)
                }
                _ => return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION")),
            }
        } else {
            None
        };
        if let Some(settings) = child_settings {
            settings.restrict(&mut features);
        }
        let policy_val: Value = serde_json::from_str(&policy_s)?;
        let policy_id = policy_val.get("policy_id").and_then(Value::as_str).unwrap_or("default").to_owned();
        let workspace_root = std::fs::canonicalize(&ws_path).unwrap_or_else(|_| PathBuf::from(&ws_path));

        let mut router_config = self.load_tier_config(session_id, baseline_tier, Some(&workspace_id))?;
        let initial_selector = self.session_selector(session_id, baseline_tier, None)?;
        self.keep_selected_model(&initial_selector, &mut router_config.enabled_pool);
        let initial_run_seq = self.next_run_seq_for_session(session_id)?;
        let job_wake = Arc::new(tokio::sync::Notify::new());
        let (idle_wake_tx, idle_wake_rx) = tokio::sync::mpsc::channel(1);
        let (busy_wake_tx, busy_wake_rx) = tokio::sync::mpsc::channel(1);
        let downgrade_store = Arc::new(harness_runtime::FileCapabilityDowngradeStore::new(
            harness_runtime::default_capability_downgrades_path(self.store.root_dir()),
        ));
        let mut cfg = SessionActorConfig::new(SessionId::new(session_id), features.clone(), router_config)
            .with_initial_run_seq(initial_run_seq)
            .with_clock(Arc::clone(&self.registry.clock))
            .with_downgrade_store(
                downgrade_store,
                harness_runtime::DEFAULT_CAPABILITY_TABLE_VERSION,
                Arc::clone(&self.registry.clock),
            )
            .with_store(Arc::new(self.store.clone()))
            .with_workspace(WorkspaceId::new(&workspace_id), workspace_root.clone())
            .with_context_config(ContextAssemblyConfig::default())
            .with_job_wake(Arc::clone(&job_wake))
            .with_idle_wake_tx(idle_wake_tx)
            .with_busy_wake_tx(busy_wake_tx)
            .with_reconstructed_context(
                reconstruct_session_context_from_events(&self.store, &SessionId::new(session_id))
                    .map_err(runtime_rpc_error)?,
            );
        cfg.auto_retry_safety_block = true;
        if let Some(settings) = child_settings {
            let (provider, model) = initial_selector
                .explicit_model
                .as_deref()
                .and_then(|m| m.split_once('/'))
                .ok_or_else(Error::invalid)?;
            let window = self.registry.resolve_context_window(provider, model).tokens;
            cfg = cfg.with_context_config(settings.context(window)).with_in_turn_rollovers(
                settings.max_rollovers,
                None,
                settings.schema(&features),
            );
        }
        cfg.initial_baseline = Some(initial_selector);

        let features_arc = Arc::new(Mutex::new(features));
        let policy_arc = Arc::new(Mutex::new(policy_id));
        let mut tool_runner_impl = SessionToolRunner::new(
            session_id.to_owned(),
            workspace_id.clone(),
            workspace_root.clone(),
            self.store.clone(),
            Arc::clone(&features_arc),
            Arc::clone(&policy_arc),
            self.dispatcher.clone(),
            Arc::clone(&self.permissions),
        );
        self.registry.configure_keeper_tool_runner(&mut tool_runner_impl);
        self.registry.configure_keeper_bash(&tool_runner_impl);
        tool_runner_impl.jobs.attach_hot_drain(harness_tools::HotDrainSignal {
            flag: Arc::clone(&self.hot_drain),
            started: Arc::clone(&self.hot_drain_started),
        });
        tool_runner_impl.window_server = Arc::downgrade(&self.registry.agy_mcp());
        tool_runner_impl.subagent_registry = Some(Arc::downgrade(&self.registry));
        automation::configure_runner(&mut tool_runner_impl, &settings_s)?;
        tool_runner_impl.set_job_wake_notify(Arc::clone(&job_wake));
        if let Some(settings) = child_settings {
            settings.apply_runner(&mut tool_runner_impl, parent_id.expect("child parent"));
            tool_runner_impl.api_child = Some(Arc::new(subagent::api::Execution::default()));
        } else {
            tool_runner_impl.attach_mcp_host(Arc::clone(&self.registry.mcp_host));
        }
        let prefetch_observations = crate::prefetch_outcome::TurnObservations::default();
        tool_runner_impl.attach_observations(prefetch_observations.clone());
        let tool_runner = Arc::new(tool_runner_impl);

        let tool_runner_dyn: Arc<dyn ToolRunner> = Arc::clone(&tool_runner) as Arc<dyn ToolRunner>;
        let session_tool_runner = Arc::clone(&tool_runner);
        self.registry.agy_mcp().register_session(session_id, workspace_root.clone(), Arc::clone(&tool_runner_dyn));

        {
            let mcp = self.registry.agy_mcp();
            let features = features_arc.lock().expect("features");
            mcp.set_browser_enabled(session_id, features.enable_browser);
            mcp.set_subagents_enabled(session_id, features.enable_subagents);
            mcp.set_skeletal_handoff_enabled(session_id, features.enable_skeletal_handoff);
            mcp.set_keeper_bash_enabled(session_id, session_tool_runner.keeper_bash_enabled.load(Ordering::Acquire));
        }
        // Capabilities are queried before the first request after a restart. Use
        // the same persisted selection as the actor, not the tier's primary.
        let mut initial_route = TierRouter::new(cfg.router_config.clone()).map_err(|_| Error::internal())?;
        if let Some(selector) = cfg.initial_baseline.clone() {
            initial_route
                .update_baseline(selector)
                .map_err(|_| Error::rpc(-32019, "指定模型不可用，请重新选择模型"))?;
        }
        let selected = initial_route.baseline().provider_id.to_string();
        let backend = Arc::new(SessionBackend {
            registry: Arc::clone(&self.registry),
            session_id: session_id.to_owned(),
            provider: Mutex::new(selected),
            api_child: session_tool_runner.api_child.clone(),
            observations: prefetch_observations.clone(),
        });
        let handle = SessionActorHandle::spawn(cfg, backend, tool_runner).map_err(|_| Error::internal())?;
        self.registry.agy_mcp().attach_actor(session_id, &handle);
        if child_settings.is_some() {
            self.registry.agy_mcp().set_disable_subagent(session_id, true);
            self.registry.agy_mcp().set_is_subagent(session_id, true);
        }
        let job_notifications = job_notifications::NotificationWorker::spawn(
            self,
            session_id.to_owned(),
            handle.clone(),
            session_tool_runner.jobs.clone(),
            Arc::clone(&features_arc),
            idle_wake_rx,
            busy_wake_rx,
        );
        let replaced = self.sessions.lock().expect("sessions").insert(
            session_id.to_owned(),
            ActiveSessionState {
                handle: handle.clone(),
                workspace_id,
                workspace_root,
                features: features_arc,
                policy_id: policy_arc,
                tool_runner: tool_runner_dyn,
                session_tool_runner,
                observations: prefetch_observations,
                _job_notifications: job_notifications,
            },
        );
        drop(replaced); // 放开会话表的锁之后再释放 / Released after the map lock.
        if self.store.list_undelivered_job_notifications(Some(session_id)).is_ok_and(|list| !list.is_empty()) {
            job_wake.notify_one();
        }
        Ok(handle)
    }
}

#[cfg(test)]
mod init_tests {
    use crate::runtime_bridge::w11_review_tests::{command, Fixture};
    use std::sync::mpsc;
    use std::time::Duration;

    // A slow cold start (history replay) of one session must not stop another session from opening.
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
