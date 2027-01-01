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
                text_pictures: None,
                program_pictures: false,
                handoff_pictures: None,
                handoff_lookup: false,
                shown: Default::default(),
                team_dispatcher: None,
                team_job: None,
                team_news: None,
                token: token.clone(),
                scoped_token: None,
                workspace_root,
                tool_runner,
                access: SessionAccess::default(),
                catalogs: Default::default(),
                turn_cancel: Arc::new(Mutex::new(CancellationToken::new())),
                activity: ToolActivity::default(),
                turn_jobs: None,
                completed: Default::default(),
                failures: Default::default(),
                hot_calls: Default::default(),
            },
        );
        Ok(token)
    }

    /// Takes the credentials back when a session closes or is archived, so that an old token calls no more tools.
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

    /// The `(HARNESS_MCP_ENDPOINT, HARNESS_MCP_TOKEN)` of this session and the path of its workspace.
    pub fn session_env(&self, session_id: &str) -> Result<(String, String, PathBuf), String> {
        let endpoint = self.ensure_started()?;
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        Ok((endpoint, reg.token.clone(), reg.workspace_root.clone()))
    }

    /// The actor that runs this session's turns; `None` for a child that runs without one.
    pub(crate) fn session_actor(&self, session_id: &str) -> Option<SessionActorHandle> {
        self.inner.sessions.lock().expect("mcp_sessions").get(session_id)?.actor.as_ref()?.upgrade()
    }

    pub(super) fn change(&self, session: &str, change: impl FnOnce(&mut SessionMcpRegistration)) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session) {
            change(reg);
        }
    }

    /// Changes what the tools of a session may do. A session that is not registered has no tools to change.
    pub(crate) fn update_access(&self, session: &str, change: impl FnOnce(&mut SessionAccess)) {
        self.change(session, |reg| change(&mut reg.access));
    }

    pub(crate) fn has_team_root(&self, session: &str) -> bool {
        self.inner.sessions.lock().expect("mcp_sessions").get(session).is_some_and(|reg| reg.access.team_root)
    }

    pub(crate) fn attach_actor(&self, session: &str, actor: &SessionActorHandle) {
        self.change(session, |reg| {
            reg.effort_handler = Some(Arc::new(actor.bridge_effort_handler()));
            reg.actor = Some(actor.downgrade());
        });
    }

    pub fn set_image_delivery(&self, session: &str, store: Option<harness_store::Store>, vision: bool) {
        self.change(session, |reg| (reg.image_store, reg.vision) = (store, vision));
    }

    pub(crate) fn set_text_pictures(&self, session: &str, reader: Option<crate::text_picture::Reader>) {
        self.change(session, |reg| reg.text_pictures = reader);
    }

    pub(crate) fn set_handoff_pictures(
        &self,
        session: &str,
        reader: Option<crate::text_picture::Reader>,
        lookup: bool,
    ) {
        self.change(session, |reg| (reg.handoff_pictures, reg.handoff_lookup) = (reader, lookup));
    }

    pub(crate) fn set_program_pictures(&self, session: &str, on: bool) {
        self.change(session, |reg| reg.program_pictures = on);
    }

    pub(crate) fn set_team_dispatcher(&self, session: &str, dispatcher: &crate::Dispatcher) {
        self.change(session, |reg| reg.team_dispatcher = Some(dispatcher.clone()));
    }

    pub(crate) fn set_team_job(&self, session: &str, job: Option<String>) {
        self.change(session, |reg| reg.team_job = job);
    }

    /// From now on the results of the calls of this run bring the news of the team along.
    pub(crate) fn set_team_news(&self, session: &str, news: Option<Arc<team::TeamNews>>) {
        self.change(session, |reg| reg.team_news = news);
    }

    pub(crate) fn set_tool_activity(&self, session: &str, activity: ToolActivity) {
        self.change(session, |reg| reg.activity = activity);
    }

    pub(crate) fn set_bridge_window(&self, session: &str, window: Option<Arc<window::WindowTurn>>) {
        self.change(session, |reg| reg.window = window);
    }
}
