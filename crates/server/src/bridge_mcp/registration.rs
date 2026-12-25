//! The sessions that may call this server: their tokens, and what their tools may do.

use super::*;

impl BridgeMcpServer {
    /// Gives a session its token for this server. A session that is already known keeps the token and gets the new runner
    /// and folder. Fails when the system has no random numbers: a token that can be guessed is worse than none.
    pub fn register_session(
        &self,
        session_id: &str,
        workspace_root: PathBuf,
        tool_runner: Arc<dyn ToolRunner>,
    ) -> crate::Result<String> {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(existing) = sessions.get_mut(session_id) {
            existing.workspace_root = workspace_root;
            existing.tool_runner = tool_runner;
            return Ok(existing.token.clone());
        }
        let token = auth::random_secret()?;
        self.inner.token_index.lock().expect("token_index").insert(token.clone(), session_id.to_owned());
        sessions.insert(
            session_id.to_owned(),
            SessionMcpRegistration {
                session_id: session_id.to_owned(),
                effort_handler: None,
                actor: None,
                window: None,
                api_window: None,
                image_store: None,
                vision: false,
                team_root: false,
                team_child: false,
                team_lead: false,
                team_dispatcher: None,
                team_job: None,
                token: token.clone(),
                scoped_token: None,
                workspace_root,
                tool_runner,
                browser_enabled: true,
                disable_subagent: false,
                subagents_off: false,
                skeletal_handoff: false,
                keeper_bash_enabled: false,
                is_subagent: false,
                catalogs: Default::default(),
                turn_cancel: Arc::new(Mutex::new(CancellationToken::new())),
                activity: ToolActivity::default(),
                turn_jobs: None,
                completed: Default::default(),
                hot_calls: Default::default(),
            },
        );
        Ok(token)
    }

    /// 会话关闭或归档时注销凭证，阻止旧 token 继续调用工具。
    pub fn unregister_session(&self, session_id: &str) {
        let removed = self.inner.sessions.lock().expect("mcp_sessions").remove(session_id);
        if let Some(reg) = removed {
            reg.turn_cancel.lock().expect("turn_cancel").cancel();
            reg.tool_runner.cancel_jobs();
            let mut index = self.inner.token_index.lock().expect("token_index");
            index.remove(&reg.token);
            if let Some(token) = reg.scoped_token {
                index.remove(&token);
            }
        }
    }

    pub fn shutdown(&self) {
        if let Some(handle) = self.inner.server_task.lock().expect("server_task").take() {
            handle.abort();
        }
        *self.inner.endpoint.lock().expect("endpoint") = None;
        let drained: Vec<_> = self.inner.sessions.lock().expect("mcp_sessions").drain().collect();
        self.inner.token_index.lock().expect("token_index").clear();
        for (_, reg) in drained {
            reg.turn_cancel.lock().expect("turn_cancel").cancel();
            reg.tool_runner.cancel_jobs();
        }
    }

    /// 获取当前会话的 `(HARNESS_MCP_ENDPOINT, HARNESS_MCP_TOKEN)` 与工作区路径。
    pub fn session_env(&self, session_id: &str) -> Result<(String, String, PathBuf), String> {
        let endpoint = self.ensure_started()?;
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        Ok((endpoint, reg.token.clone(), reg.workspace_root.clone()))
    }

    pub(crate) fn attach_actor(&self, session_id: &str, actor: &SessionActorHandle) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.effort_handler = Some(Arc::new(actor.bridge_effort_handler()));
            reg.actor = Some(actor.downgrade());
        }
    }

    /// The actor that runs this session's turns; `None` for a child that runs without one.
    pub(crate) fn session_actor(&self, session_id: &str) -> Option<SessionActorHandle> {
        self.inner.sessions.lock().expect("mcp_sessions").get(session_id)?.actor.as_ref()?.upgrade()
    }

    pub fn set_image_delivery(&self, session: &str, store: Option<harness_store::Store>, vision: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("sessions").get_mut(session) {
            reg.image_store = store;
            reg.vision = vision;
        }
    }

    pub(crate) fn set_team_access(&self, sid: &str, root: bool, child: bool, lead: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(sid) {
            (reg.team_root, reg.team_child, reg.team_lead) = (root, child, lead);
        }
    }

    pub(crate) fn set_team_dispatcher(&self, sid: &str, dispatcher: &crate::Dispatcher) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(sid) {
            reg.team_dispatcher = Some(dispatcher.clone());
        }
    }

    pub(crate) fn set_team_job(&self, sid: &str, job: Option<String>) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(sid) {
            reg.team_job = job;
        }
    }

    pub(crate) fn has_team_root(&self, sid: &str) -> bool {
        self.inner.sessions.lock().expect("mcp_sessions").get(sid).is_some_and(|reg| reg.team_root)
    }

    pub fn set_browser_enabled(&self, session_id: &str, enabled: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.browser_enabled = enabled;
        }
    }

    pub fn set_subagents_enabled(&self, session_id: &str, enabled: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.subagents_off = !enabled;
        }
    }

    pub(crate) fn set_skeletal_handoff_enabled(&self, session_id: &str, enabled: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.skeletal_handoff = enabled;
        }
    }

    pub(crate) fn set_keeper_bash_enabled(&self, session_id: &str, enabled: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.keeper_bash_enabled = enabled;
        }
    }

    pub fn set_disable_subagent(&self, session_id: &str, disable: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.disable_subagent = disable;
        }
    }

    pub(crate) fn set_is_subagent(&self, session_id: &str, is_subagent: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.is_subagent = is_subagent;
        }
    }
}
