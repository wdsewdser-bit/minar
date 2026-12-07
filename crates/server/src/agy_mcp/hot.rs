//! P1b-1 drains MCP calls; it never retries a tool with an ambiguous outcome.
use super::*;
use axum::{
    extract::Request,
    middleware::Next,
    response::{IntoResponse, Response},
};
use harness_store::Store;

#[derive(Default)]
pub(super) struct Admission {
    closed: bool,
    pending: usize,
}

struct Admitted(Arc<AgyMcpInner>);

impl Drop for Admitted {
    fn drop(&mut self) {
        self.0.hot_admission.lock().expect("MCP admission").pending -= 1;
    }
}

impl Admitted {
    fn try_enter(inner: Arc<AgyMcpInner>) -> Option<Self> {
        {
            let mut state = inner.hot_admission.lock().expect("MCP admission");
            if state.closed {
                return None;
            }
            state.pending += 1;
        }
        Some(Self(inner))
    }
}

pub(super) async fn admit_request(
    State(inner): State<Arc<AgyMcpInner>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(_admitted) = Admitted::try_enter(inner) else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
            "ok": false, "is_error": true, "output": "NOT_STARTED: hot deploy admission is closed"
        }))).into_response();
    };
    next.run(request).await
}

pub(crate) type Deployer =
    Arc<dyn Fn(String, PathBuf) -> BoxFuture<Result<Value, String>> + Send + Sync>;

pub(super) fn deploy_tool_definition() -> Value {
    json!({
        "name":"deploy_hot",
        "description":"Queue an already staged Minar release for experimental hot deploy. A queued reply is not a successful switch. The current Claude batch receives the result at its next boundary.",
        "inputSchema":{"type":"object","properties":{"release_dir":{"type":"string"}},
            "required":["release_dir"],"additionalProperties":false}
    })
}

pub(super) fn deployer_for(
    inner: &AgyMcpInner,
    reg: &SessionMcpRegistration,
    name: &str,
    headers: &HeaderMap,
) -> Option<Deployer> {
    if name != "deploy_hot"
        || reg.is_subagent
        || reg.disable_subagent
        || reg.scoped_token.is_none()
        || reg.turn_jobs.is_none()
        || reg.tool_runner.readonly_tool_access().is_some()
    {
        return None;
    }
    let catalog = headers.get("x-harness-mcp-catalog")?.to_str().ok()?;
    let pinned = reg.catalogs.lock().expect("mcp catalogs");
    pinned
        .get(catalog)?
        .iter()
        .any(|tool| tool["name"] == name)
        .then(|| inner.hot_deployer.lock().expect("hot deployer").clone())
        .flatten()
}

pub(crate) async fn enqueue_deploy(deploy: Deployer, sid: &str, args: &Value) -> ToolExecResult {
    let Some(release) = args["release_dir"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return jobs::failure(
            "deploy_hot requires the absolute path to a staged release directory",
        );
    };
    // The authenticated scope, never a caller-supplied ID, selects the deployer's hook.
    match deploy(sid.to_owned(), release).await {
        Ok(queued) => ToolExecResult::ok_readonly(queued.to_string()),
        Err(error) => jobs::failure(&error),
    }
}

// Never derive Debug: tokens and tool outputs are only sent in the volatile keeper manifest.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct HotMcpSession {
    token: String,
    scoped_token: Option<String>,
    catalogs: HashMap<String, Vec<Value>>,
    window: Option<window::HotWindowTurn>,
    completed: Vec<(CallId, String, ToolExecResult)>,
    browser_enabled: bool,
    disable_subagent: bool,
    is_subagent: bool,
    team: (bool, bool, bool),
    team_job: Option<String>,
    team_dispatch: bool,
    image_delivery: bool,
    vision: bool,
}

impl HotMcpSession {
    pub(crate) fn scoped_token(&self) -> Option<&str> {
        self.scoped_token.as_deref()
    }
}

impl AgyMcpServer {
    /// Only the managed experimental brain installs this callback.
    pub fn set_hot_deployer(
        &self,
        deploy: impl Fn(String, PathBuf) -> BoxFuture<Result<Value, String>> + Send + Sync + 'static,
    ) {
        *self.inner.hot_deployer.lock().expect("hot deployer") = Some(Arc::new(deploy));
    }

    /// Only the explicitly managed brain installs this callback.
    pub(crate) fn hot_native_deployer(&self) -> Option<Deployer> {
        self.inner.hot_deployer.lock().expect("hot deployer").clone()
    }

    pub(crate) fn hot_port(&self) -> Option<u16> {
        let endpoint = self.inner.endpoint.lock().expect("endpoint");
        endpoint
            .as_deref()
            .and_then(|ep| {
                ep.strip_prefix("http://127.0.0.1:")?
                    .strip_suffix("/mcp/tool")
            })
            .and_then(|port| port.parse().ok())
    }

    /// Close only once all SDK hooks have finished their boundary callbacks.
    /// Existing handlers settle normally. P1b-2 will transfer explicit waits instead.
    pub(crate) fn hot_set_admission(&self, open: bool) {
        self.inner
            .hot_admission
            .lock()
            .expect("MCP admission")
            .closed = !open;
    }

    pub(crate) fn hot_requests_pending(&self) -> usize {
        self.inner
            .hot_admission
            .lock()
            .expect("MCP admission")
            .pending
    }

    pub(crate) fn bind_hot_listener(&self, port: u16) -> Result<(), String> {
        self.hot_set_admission(false);
        self.start_at(Some(port))?;
        if self.hot_port() != Some(port) {
            return Err("MCP listener already bound on a different port".into());
        }
        Ok(())
    }

    /// Release only the HTTP listener. Cold shutdown would cancel tools and clear tokens.
    pub(crate) async fn release_hot_listener(&self) -> Result<(), String> {
        {
            let admission = self.inner.hot_admission.lock().expect("MCP admission");
            if !admission.closed || admission.pending != 0 {
                return Err("MCP callbacks have not settled".into());
            }
        }
        let task = self.inner.server_task.lock().expect("server_task").take();
        *self.inner.endpoint.lock().expect("endpoint") = None;
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        Ok(())
    }

    pub(crate) async fn snapshot_hot_session(&self, sid: &str) -> Result<HotMcpSession, String> {
        let reg = self
            .inner
            .sessions
            .lock()
            .expect("mcp_sessions")
            .get(sid)
            .cloned()
            .ok_or_else(|| "Claude session has no registered tools".to_owned())?;
        let window = match reg.window {
            Some(window) => Some(window.snapshot_hot().await?),
            None => None,
        };
        let catalogs = reg
            .catalogs
            .lock()
            .expect("mcp catalogs")
            .iter()
            .map(|(id, tools)| (id.clone(), tools.to_vec()))
            .collect();
        let completed = reg.completed.lock().expect("completed tools").clone();
        Ok(HotMcpSession {
            token: reg.token,
            scoped_token: reg.scoped_token,
            catalogs,
            window,
            completed,
            browser_enabled: reg.browser_enabled,
            disable_subagent: reg.disable_subagent,
            is_subagent: reg.is_subagent,
            team: (reg.team_root, reg.team_child, reg.team_lead),
            team_job: reg.team_job,
            team_dispatch: reg.team_dispatcher.is_some(),
            image_delivery: reg.image_store.is_some(),
            vision: reg.vision,
        })
    }

    /// Restore after binding the new session's actor, input control, cancellation, and handlers.
    pub(crate) fn restore_hot_session(
        &self,
        sid: &str,
        saved: HotMcpSession,
        store: Store,
        dispatcher: crate::Dispatcher,
    ) -> Result<(), String> {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions
            .get_mut(sid)
            .ok_or_else(|| "Claude session has no registered tools".to_owned())?;
        let mut index = self.inner.token_index.lock().expect("token_index");
        index.remove(&reg.token);
        if let Some(old) = reg.scoped_token.take() {
            index.remove(&old);
        }
        reg.token = saved.token;
        reg.scoped_token = saved.scoped_token;
        index.insert(reg.token.clone(), sid.to_owned());
        if let Some(scoped) = &reg.scoped_token {
            index.insert(scoped.clone(), sid.to_owned());
        }
        *reg.catalogs.lock().expect("mcp catalogs") = saved
            .catalogs
            .into_iter()
            .map(|(id, tools)| (id, tools.into()))
            .collect();
        *reg.completed.lock().expect("completed tools") = saved.completed;
        (reg.team_root, reg.team_child, reg.team_lead) = saved.team;
        reg.team_job = saved.team_job;
        reg.team_dispatcher = saved.team_dispatch.then(|| dispatcher.clone());
        reg.image_store = saved.image_delivery.then(|| store.clone());
        reg.vision = saved.vision;
        reg.browser_enabled = saved.browser_enabled;
        reg.disable_subagent = saved.disable_subagent;
        reg.is_subagent = saved.is_subagent;
        reg.window = saved
            .window
            .map(|state| Arc::new(window::WindowTurn::restore_hot(state, store, dispatcher)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hot_mcp_close_preserves_admitted_request_until_settled() {
        let server = AgyMcpServer::new();
        let request = Admitted::try_enter(server.inner.clone()).unwrap();
        server.hot_set_admission(false);
        assert!(Admitted::try_enter(server.inner.clone()).is_none());
        assert_eq!(server.hot_requests_pending(), 1);
        drop(request);
        assert_eq!(server.hot_requests_pending(), 0);
        server.hot_set_admission(true);
        assert!(Admitted::try_enter(server.inner.clone()).is_some());
    }
}
