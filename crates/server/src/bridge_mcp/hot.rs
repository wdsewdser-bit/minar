//! Managed Claude MCP callbacks: retire an admitted handler or transfer its proven wait, never replay unknown work.
use super::*;
use axum::{
    extract::Request,
    middleware::Next,
    response::{IntoResponse, Response},
};
use harness_store::Store;
use std::collections::HashSet;
use std::time::Duration;

/// The park gate of the bridge opens by itself after the same time, so a switch that nobody ends
/// cannot hold a turn for good.
const HOLD_LIMIT: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct Admission {
    closed: bool,
    pending: usize,
    /// Sessions that start no new keyed tool call, each with the SDK ids of the calls that were told to
    /// come back after the verdict. Calls admitted earlier are counted in `by_session`.
    blocked: HashMap<String, HashSet<String>>,
    by_session: HashMap<String, usize>,
    keeper: Option<String>,
    deploy: Option<u64>,
    /// Wakes the calls that are held.
    changed: Arc<tokio::sync::Notify>,
}

enum Entry {
    Admitted(Admitted),
    /// The switch is still being prepared: the call waits, and runs here if the switch is given up.
    Held,
    Refused,
}

struct Admitted(Arc<BridgeMcpInner>, Option<String>);

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut state = self.0.hot_admission.lock().expect("MCP admission");
        state.pending -= 1;
        if let Some(sid) = &self.1 {
            if let Some(n) = state.by_session.get_mut(sid) {
                *n -= 1;
                if *n == 0 {
                    state.by_session.remove(sid);
                }
            }
        }
    }
}

/// `tool_session` is set only for keyed tool calls of an authenticated session.
fn try_enter(inner: &Arc<BridgeMcpInner>, tool_session: Option<&str>) -> Entry {
    let mut state = inner.hot_admission.lock().expect("MCP admission");
    let blocked = tool_session.is_some_and(|sid| state.blocked.contains_key(sid));
    if blocked && !state.closed && state.deploy.is_none() {
        return Entry::Held;
    }
    if blocked || state.closed {
        return Entry::Refused;
    }
    state.pending += 1;
    if let Some(sid) = tool_session {
        *state.by_session.entry(sid.to_owned()).or_default() += 1;
    }
    Entry::Admitted(Admitted(Arc::clone(inner), tool_session.map(str::to_owned)))
}

/// `None`: this server does not run the call.
async fn enter(inner: &Arc<BridgeMcpInner>, tool_session: Option<&str>) -> Option<Admitted> {
    let changed = Arc::clone(&inner.hot_admission.lock().expect("MCP admission").changed);
    loop {
        let woken = changed.notified(); // registered before the look at the state, so no change is missed
        match try_enter(inner, tool_session) {
            Entry::Admitted(admitted) => return Some(admitted),
            Entry::Refused => return None,
            Entry::Held => {
                if tokio::time::timeout(HOLD_LIMIT, woken).await.is_err() {
                    let mut state = inner.hot_admission.lock().expect("MCP admission");
                    tool_session.map(|sid| state.blocked.remove(sid));
                }
            }
        }
    }
}

fn keyed_tool_session(inner: &BridgeMcpInner, request: &Request) -> Option<String> {
    if request.method() != axum::http::Method::POST
        || request.uri().path() != "/mcp/tool"
        || !request.headers().contains_key("x-harness-mcp-call-key")
    {
        return None;
    }
    let token = request.headers().get("x-harness-mcp-token")?.to_str().ok()?.trim().to_owned();
    inner.token_index.lock().expect("token_index").get(&token).cloned()
}

/// Tell the adapter to send a call again after the verdict. Until then the SDK lists it as an open tool.
fn defer(inner: &BridgeMcpInner, sid: &str, headers: &HeaderMap) -> Option<McpHttpReply> {
    authorized_session(inner, headers).ok()?.scoped_token?;
    let reply = resend(inner, "not_started")?;
    if let Some(deferred) = inner.hot_admission.lock().expect("MCP admission").blocked.get_mut(sid) {
        deferred.extend(sdk_tool_id(headers));
    }
    Some(reply)
}

fn sdk_tool_id(headers: &HeaderMap) -> Option<String> {
    headers.get("x-harness-sdk-tool-use-id")?.to_str().ok().map(str::to_owned)
}

pub(super) async fn admit_request(State(inner): State<Arc<BridgeMcpInner>>, request: Request, next: Next) -> Response {
    let tool_session = keyed_tool_session(&inner, &request);
    let Some(_admitted) = enter(&inner, tool_session.as_deref()).await else {
        // Legacy calls and other callback routes keep the existing 503 behavior. An adapter
        // that receives handoff.not_started can safely send its not-yet-admitted call after GO.
        if let Some(reply) = tool_session.and_then(|sid| defer(&inner, &sid, request.headers())) {
            return reply.into_response();
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false, "is_error": true, "output": "NOT_STARTED: hot deploy admission is closed"
            })),
        )
            .into_response();
    };
    next.run(request).await
}

pub(crate) type Deployer = Arc<dyn Fn(String, PathBuf) -> BoxFuture<Result<Value, String>> + Send + Sync>;

pub(super) fn deploy_tool_definition() -> Value {
    json!({
        "name":"deploy_hot",
        "description":"Queue an already staged Minar release for experimental hot deploy. A queued reply is not a successful switch. The current Claude batch receives the result at its next boundary.",
        "inputSchema":{"type":"object","properties":{"release_dir":{"type":"string"}},
            "required":["release_dir"],"additionalProperties":false}
    })
}

pub(super) fn deployer_for(
    inner: &BridgeMcpInner,
    reg: &SessionMcpRegistration,
    name: &str,
    headers: &HeaderMap,
) -> Option<Deployer> {
    if name != "deploy_hot"
        || reg.access.is_subagent
        || reg.access.disable_subagent
        || reg.scoped_token.is_none()
        || reg.turn_jobs.is_none()
        || reg.tool_runner.readonly_tool_access().is_some()
    {
        return None;
    }
    let catalog = headers.get("x-harness-mcp-catalog")?.to_str().ok()?;
    let mut pinned = reg.catalogs.lock().expect("mcp catalogs");
    pinned
        .get(catalog)?
        .iter()
        .any(|tool| tool["name"] == name)
        .then(|| inner.hot_deployer.lock().expect("hot deployer").clone())
        .flatten()
}

pub(crate) async fn enqueue_deploy(deploy: Deployer, sid: &str, args: &Value) -> ToolExecResult {
    let Some(release) = args["release_dir"].as_str().map(PathBuf::from).filter(|p| p.is_absolute()) else {
        return jobs::failure("deploy_hot requires the absolute path to a staged release directory");
    };
    // The authenticated scope, never a caller-supplied ID, selects the deployer's hook.
    match deploy(sid.to_owned(), release).await {
        Ok(queued) => ToolExecResult::ok_readonly(queued.to_string()),
        Err(error) => jobs::failure(&error),
    }
}

// Each active call has exactly one future owner. A freeze message is handled *instead of*
// polling that future, so the original execution cannot race between inspecting the
// approval and dropping its receiver. A closed freeze channel is not a re-attachable wait.
type Freeze = tokio::sync::oneshot::Sender<()>;
type WaitReply = tokio::sync::watch::Receiver<Option<McpHttpReply>>;
pub(super) type Calls = HashMap<String, HotCall>;
pub(super) enum HotCall {
    Running { freeze: tokio::sync::mpsc::UnboundedSender<Freeze>, reply: WaitReply },
    Saved(Receipt),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) enum Receipt {
    Waiting { sdk_id: String, request: McpToolRequest, wait: Value },
    Done { status: u16, body: Value },
}

pub(super) fn retire_finished(calls: &Mutex<Calls>) {
    calls.lock().expect("hot callbacks").retain(|_, c| match c {
        HotCall::Saved(Receipt::Done { .. }) => false,
        HotCall::Running { freeze, .. } => !freeze.is_closed(),
        HotCall::Saved(Receipt::Waiting { .. }) => true,
    });
}

struct RunningCallGuard {
    calls: Arc<Mutex<Calls>>,
    key: String,
    active: bool,
}

impl Drop for RunningCallGuard {
    fn drop(&mut self) {
        if self.active {
            let mut calls = self.calls.lock().expect("hot callbacks");
            if matches!(calls.get(&self.key), Some(HotCall::Running { .. })) {
                calls.remove(&self.key);
            }
        }
    }
}

pub(super) fn managed(inner: &BridgeMcpInner) -> bool {
    inner.hot_admission.lock().expect("MCP admission").keeper.is_some()
}

fn resend(inner: &BridgeMcpInner, disposition: &str) -> Option<McpHttpReply> {
    let gate = inner.hot_admission.lock().expect("MCP admission");
    Some((
        StatusCode::OK,
        Json(json!({"handoff":{
            "resend": disposition, "keeper":gate.keeper.as_ref()?, "deploy_id":gate.deploy?
        }})),
    ))
}

fn uncertain() -> McpHttpReply {
    (
        StatusCode::CONFLICT,
        Json(json!({"ok":false,"is_error":true,
        "output":"MCP_OUTCOME_UNKNOWN: no transferable wait or completed reply; tool was not run again"})),
    )
}

pub(super) async fn run_keyed_call(
    inner: &BridgeMcpInner,
    reg: &SessionMcpRegistration,
    headers: &HeaderMap,
    id: CallId,
    mut req: McpToolRequest,
) -> McpHttpReply {
    let sdk_id = sdk_tool_id(headers);
    let (tx, mut freezes) = tokio::sync::mpsc::unbounded_channel();
    let (finished, shared_reply) = tokio::sync::watch::channel(None);
    let join = {
        let mut calls = reg.hot_calls.lock().expect("hot callbacks");
        calls.retain(|_, c| !matches!(c, HotCall::Running { freeze, .. } if freeze.is_closed()));
        let existing = match calls.get(id.as_str()) {
            Some(HotCall::Saved(Receipt::Done { status, body })) => {
                return (StatusCode::from_u16(*status).expect("stored HTTP status"), Json(body.clone()))
            }
            Some(HotCall::Saved(Receipt::Waiting { request, .. })) => {
                if let Some(reply) = resend(inner, "reattach") {
                    return reply;
                }
                req = request.clone(); // original command, not the parameters of a re-sent request
                None
            }
            Some(HotCall::Running { reply, .. }) => Some(reply.clone()),
            None if headers.contains_key("x-harness-mcp-reattach") => return uncertain(),
            None => None,
        };
        if existing.is_none() {
            calls.insert(id.as_str().to_owned(), HotCall::Running { freeze: tx, reply: shared_reply });
        }
        existing
    };
    if let Some(mut joined) = join {
        // Listen to the same execution, never start a second one. A dropped owner with
        // neither a reply nor a transferable wait is explicitly uncertain.
        return joined.wait_for(Option::is_some).await.ok().and_then(|v| v.clone()).unwrap_or_else(uncertain);
    }
    let mut guard = RunningCallGuard { calls: Arc::clone(&reg.hot_calls), key: id.as_str().to_owned(), active: true };
    let mut exec = Box::pin(execute_mcp_tool(inner, reg, headers, req.clone(), Some(id.clone())));
    loop {
        tokio::select! {
            result = &mut exec => {
                let (status, body) = &result;
                reg.hot_calls.lock().expect("hot callbacks").insert(id.as_str().to_owned(),
                    HotCall::Saved(Receipt::Done { status: status.as_u16(), body: body.0.clone() }));
                guard.active = false;
                if finished.receiver_count() > 0 { let _ = finished.send(Some(result.clone())); }
                return result;
            }
            Some(ack) = freezes.recv() => {
                if let (Some(sdk_id), Some(reply)) = (sdk_id.as_ref(), resend(inner, "reattach")) {
                    if let Some(wait) = reg.tool_runner.hot_wait_ref(&id) {
                        drop(exec); // retire the original waiter before rebinding the same durable permission
                        if let Err(error) = reg.tool_runner.restore_hot_wait(&id, &wait) {
                            let body = json!({"ok": false, "is_error":true, "output": format!("MCP_WAIT_REATTACH_FAILED: {error}")});
                            reg.hot_calls.lock().expect("hot callbacks").insert(id.as_str().to_owned(),
                                HotCall::Saved(Receipt::Done { status: 500, body: body.clone() }));
                            guard.active = false;
                            let _ = ack.send(());
                            let result = (StatusCode::INTERNAL_SERVER_ERROR, Json(body));
                            if finished.receiver_count() > 0 { let _ = finished.send(Some(result.clone())); }
                            return result;
                        }
                        reg.hot_calls.lock().expect("hot callbacks").insert(id.as_str().to_owned(),
                            HotCall::Saved(Receipt::Waiting { sdk_id: sdk_id.clone(), request: req, wait }));
                        guard.active = false;
                        let _ = ack.send(());
                        if finished.receiver_count() > 0 { let _ = finished.send(Some(reply.clone())); }
                        return reply;
                    }
                }
                let _ = ack.send(());
            }
        }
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
    replies: HashMap<String, Receipt>,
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
    /// Ephemeral callback receipts naming a child need that exact supervisor in this cut.
    pub(crate) fn hot_child_wait_ids(&self) -> Result<Vec<&str>, String> {
        self.replies
            .values()
            .filter_map(|receipt| match receipt {
                Receipt::Waiting { wait, .. } if wait["kind"] == "child" => {
                    Some(wait["child_id"].as_str().ok_or_else(|| "missing child wait identity".into()))
                }
                _ => None,
            })
            .collect()
    }

    pub(crate) fn scoped_token(&self) -> Option<&str> {
        self.scoped_token.as_deref()
    }
}

impl BridgeMcpServer {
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

    pub(crate) fn hot_managed_callbacks(&self) -> bool {
        managed(&self.inner)
    }

    pub fn set_hot_keeper_endpoint(&self, endpoint: String) {
        self.inner.hot_admission.lock().expect("MCP admission").keeper = Some(endpoint);
    }

    /// From here on a wait can be saved, and a held call is told to come back after the verdict.
    pub(crate) fn hot_begin_handoff(&self, id: u64) {
        let mut admission = self.inner.hot_admission.lock().expect("MCP admission");
        admission.deploy = Some(id);
        admission.changed.notify_waiters();
    }

    fn hot_calls(&self, sid: &str) -> Option<Arc<Mutex<Calls>>> {
        self.inner.sessions.lock().expect("mcp_sessions").get(sid).map(|r| r.hot_calls.clone())
    }

    /// The calls of this session that nothing runs before the verdict, by their SDK id: saved waits, and
    /// calls that were told to come back. Freezes the waits that can be saved.
    pub(crate) async fn hot_held_calls(&self, sid: &str) -> Vec<String> {
        self.freeze_hot_waits(sid).await;
        let mut held = self.hot_wait_ids(sid);
        held.extend(
            self.inner.hot_admission.lock().expect("MCP admission").blocked.get(sid).into_iter().flatten().cloned(),
        );
        held
    }

    async fn freeze_hot_waits(&self, sid: &str) {
        let Some(calls) = self.hot_calls(sid) else { return };
        let acks: Vec<_> = calls
            .lock()
            .expect("hot callbacks")
            .values()
            .filter_map(|call| {
                let HotCall::Running { freeze: sender, .. } = call else {
                    return None;
                };
                let (tx, rx) = tokio::sync::oneshot::channel();
                sender.send(tx).ok().map(|()| rx)
            })
            .collect();
        for ack in acks {
            let _ = ack.await;
        }
    }

    fn hot_wait_ids(&self, sid: &str) -> Vec<String> {
        self.hot_calls(sid)
            .map(|calls| {
                calls
                    .lock()
                    .expect("hot callbacks")
                    .values()
                    .filter_map(|entry| {
                        if let HotCall::Saved(Receipt::Waiting { sdk_id, .. }) = entry {
                            Some(sdk_id.clone())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn hot_window_budget_error(&self, sid: &str) -> Option<String> {
        let window = self.inner.sessions.lock().expect("MCP sessions").get(sid)?.window.clone()?;
        window.budget_exhausted().then(|| window.budget_message())
    }

    pub(crate) fn hot_port(&self) -> Option<u16> {
        let endpoint = self.inner.endpoint.lock().expect("endpoint");
        endpoint
            .as_deref()
            .and_then(|ep| ep.strip_prefix("http://127.0.0.1:")?.strip_suffix("/mcp/tool"))
            .and_then(|port| port.parse().ok())
    }

    /// Close only once all SDK hooks have finished their boundary callbacks.
    /// Freeze only the handlers whose underlying wait has already been explicitly identified.
    pub(crate) fn hot_set_admission(&self, open: bool) {
        let mut admission = self.inner.hot_admission.lock().expect("MCP admission");
        admission.closed = !open;
        if open {
            admission.deploy = None;
            admission.blocked.clear();
            admission.changed.notify_waiters();
        }
    }

    /// Hold the new keyed tool calls of one session until the switch happens or is given up.
    pub(crate) fn hot_block_session(&self, sid: &str) {
        self.inner.hot_admission.lock().expect("MCP admission").blocked.entry(sid.to_owned()).or_default();
    }

    #[cfg(test)]
    pub(crate) fn hot_blocked_sessions(&self) -> usize {
        self.inner.hot_admission.lock().expect("MCP admission").blocked.len()
    }

    /// Tool calls of this session admitted before the block and not yet finished or frozen.
    pub(crate) fn hot_session_inflight(&self, sid: &str) -> usize {
        self.inner.hot_admission.lock().expect("MCP admission").by_session.get(sid).copied().unwrap_or(0)
    }

    pub(crate) fn hot_requests_pending(&self) -> usize {
        self.inner.hot_admission.lock().expect("MCP admission").pending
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
        let catalogs =
            reg.catalogs.lock().expect("mcp catalogs").iter().map(|(id, tools)| (id.clone(), tools.to_vec())).collect();
        let completed = reg.completed.lock().expect("completed tools").clone();
        let replies = reg
            .hot_calls
            .lock()
            .expect("hot callbacks")
            .iter()
            .map(|(id, call)| match call {
                HotCall::Saved(receipt) => Ok((id.clone(), receipt.clone())),
                HotCall::Running { .. } => Err("MCP callback has no transferable wait or completed reply".to_owned()),
            })
            .collect::<Result<_, _>>()?;
        Ok(HotMcpSession {
            replies,
            token: reg.token,
            scoped_token: reg.scoped_token,
            catalogs,
            window,
            completed,
            browser_enabled: reg.access.browser_enabled,
            disable_subagent: reg.access.disable_subagent,
            is_subagent: reg.access.is_subagent,
            team: (reg.access.team_root, reg.access.team_child, reg.access.team_lead),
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
        let reg = sessions.get_mut(sid).ok_or_else(|| "Claude session has no registered tools".to_owned())?;
        for (id, receipt) in &saved.replies {
            if let Receipt::Waiting { wait, .. } = receipt {
                reg.tool_runner.restore_hot_wait(&CallId::new(id.clone()), wait)?;
            }
        }
        *reg.hot_calls.lock().expect("hot callbacks") =
            saved.replies.into_iter().map(|(id, receipt)| (id, HotCall::Saved(receipt))).collect();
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
        reg.catalogs
            .lock()
            .expect("mcp catalogs")
            .replace_all(saved.catalogs.into_iter().map(|(id, tools)| (id, tools.into())));
        *reg.completed.lock().expect("completed tools") = saved.completed;
        (reg.access.team_root, reg.access.team_child, reg.access.team_lead) = saved.team;
        reg.team_job = saved.team_job;
        reg.team_dispatcher = saved.team_dispatch.then(|| dispatcher.clone());
        reg.image_store = saved.image_delivery.then(|| store.clone());
        reg.vision = saved.vision;
        reg.access.browser_enabled = saved.browser_enabled;
        reg.access.disable_subagent = saved.disable_subagent;
        reg.access.is_subagent = saved.is_subagent;
        reg.window = saved.window.map(|state| Arc::new(window::WindowTurn::restore_hot(state, store, dispatcher)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[derive(Default)]
    struct ApprovalFixture {
        waiting: AtomicBool,
        rebound: AtomicBool,
        effects: AtomicUsize,
        entered: tokio::sync::Notify,
    }
    impl ToolRunner for ApprovalFixture {
        fn hot_wait_ref(&self, _: &CallId) -> Option<Value> {
            self.waiting.load(Ordering::Acquire).then(|| json!({"kind":"synthetic_approval","id":"same"}))
        }
        fn restore_hot_wait(&self, _: &CallId, wait: &Value) -> Result<(), String> {
            assert_eq!(wait["id"], "same");
            self.rebound.store(true, Ordering::Release);
            Ok(())
        }
        fn execute(&self, id: CallId, _: String, args: Value, _: CancellationToken) -> BoxFuture<ToolExecResult> {
            if !self.rebound.load(Ordering::Acquire) {
                self.waiting.store(true, Ordering::Release);
                self.entered.notify_one();
                return Box::pin(std::future::pending());
            }
            self.effects.fetch_add(1, Ordering::AcqRel);
            Box::pin(async move { ToolExecResult::ok_readonly(format!("{}:{}", id.as_str(), args["fixture"])) })
        }
    }
    fn start_fixture(server: &BridgeMcpServer, runner: Arc<ApprovalFixture>, dir: &std::path::Path) {
        server.set_hot_keeper_endpoint("fixture-keeper".into());
        server.register_session("s", dir.into(), runner).unwrap();
        let cancel = CancellationToken::new();
        server.bind_bridge_turn(
            "s",
            "run".into(),
            &cancel,
            cancel.clone(),
            Some(("scoped".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
        );
    }
    fn invoke(
        server: &BridgeMcpServer,
        key: &str,
        was_started: bool,
        value: &str,
    ) -> impl std::future::Future<Output = McpHttpReply> + Send + 'static {
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", "scoped".parse().unwrap());
        headers.insert("x-harness-mcp-call-key", key.parse().unwrap());
        headers.insert("x-harness-sdk-tool-use-id", "sdk-tool-use".parse().unwrap());
        if was_started {
            headers.insert("x-harness-mcp-reattach", "1".parse().unwrap());
        }
        let req =
            McpToolRequest { tool: "edit".into(), arguments: json!({"fixture":value}), call_id: Some("1".into()) };
        handle_mcp_tool(State(server.inner.clone()), headers, Json(req))
    }

    #[tokio::test]
    async fn hot_mcp_handoff_reattaches_original_and_returns_exact_finished_reply() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let dispatcher = crate::Dispatcher::new(store.clone()).unwrap();
        let old = BridgeMcpServer::new();
        let first = Arc::new(ApprovalFixture::default());
        start_fixture(&old, first.clone(), dir.path());
        let running = tokio::spawn(invoke(&old, "fixture-key", false, "original"));
        first.entered.notified().await;
        old.hot_begin_handoff(42);
        assert_eq!(old.hot_held_calls("s").await, ["sdk-tool-use"]);
        assert_eq!(
            running.await.unwrap().1["handoff"],
            json!({"resend":"reattach","deploy_id":42,"keeper":"fixture-keeper"})
        );
        assert_eq!(first.effects.load(Ordering::Acquire), 0);
        let bytes = serde_json::to_vec(&old.snapshot_hot_session("s").await.unwrap()).unwrap();
        let new = BridgeMcpServer::new();
        let second = Arc::new(ApprovalFixture::default());
        start_fixture(&new, second.clone(), dir.path());
        new.restore_hot_session("s", serde_json::from_slice(&bytes).unwrap(), store, dispatcher).unwrap();
        new.hot_set_admission(true);
        let first_reply = invoke(&new, "fixture-key", true, "resender text").await;
        assert_eq!(first_reply.0, StatusCode::OK);
        assert_eq!(first_reply.1["output"], "mcp_fixture-key:\"original\"");
        let repeat = invoke(&new, "fixture-key", true, "never used").await;
        assert_eq!((first_reply.0, &first_reply.1 .0), (repeat.0, &repeat.1 .0));
        let ambiguous = invoke(&new, "not-in-manifest", true, "never run").await;
        assert_eq!(ambiguous.0, StatusCode::CONFLICT);
        assert_eq!(second.effects.load(Ordering::Acquire), 1);
        assert_eq!(new.take_completed("s").len(), 1);
        assert!(new.hot_calls("s").unwrap().lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hot_mcp_close_preserves_admitted_request_until_settled() {
        let server = BridgeMcpServer::new();
        let request = enter(&server.inner, None).await.unwrap();
        server.hot_set_admission(false);
        assert!(enter(&server.inner, None).await.is_none());
        assert_eq!(server.hot_requests_pending(), 1);
        drop(request);
        assert_eq!(server.hot_requests_pending(), 0);
        server.hot_set_admission(true);
        assert!(enter(&server.inner, None).await.is_some());
    }

    #[tokio::test]
    async fn a_blocked_session_keeps_only_its_new_keyed_calls_out_and_counts_the_earlier_ones() {
        let server = BridgeMcpServer::new();
        let early = enter(&server.inner, Some("s")).await.unwrap();
        server.hot_block_session("s");
        server.hot_begin_handoff(42);
        assert_eq!(server.hot_session_inflight("s"), 1);
        assert!(enter(&server.inner, Some("s")).await.is_none());
        // Another session and non-tool callbacks go on.
        assert!(enter(&server.inner, Some("other")).await.is_some());
        assert!(enter(&server.inner, None).await.is_some());
        drop(early);
        assert_eq!(server.hot_session_inflight("s"), 0);
        server.hot_set_admission(true);
        assert!(enter(&server.inner, Some("s")).await.is_some());
    }

    /// A new call of the blocked session "s".
    fn held_call(server: &BridgeMcpServer) -> BoxFuture<Option<Admitted>> {
        let inner = Arc::clone(&server.inner);
        let mut call: BoxFuture<_> = Box::pin(async move { enter(&inner, Some("s")).await });
        assert!((&mut call).now_or_never().is_none(), "the call waits while the switch is being prepared");
        call
    }

    #[tokio::test]
    async fn a_held_call_runs_here_when_the_switch_is_given_up() {
        let server = BridgeMcpServer::new();
        server.hot_block_session("s");
        let call = held_call(&server);
        server.hot_set_admission(true);
        assert!(call.await.is_some());
    }

    #[tokio::test]
    async fn a_held_call_comes_back_after_the_verdict_when_the_handoff_begins() {
        let dir = tempfile::tempdir().unwrap();
        let server = BridgeMcpServer::new();
        start_fixture(&server, Arc::new(ApprovalFixture::default()), dir.path());
        server.hot_block_session("s");
        let call = held_call(&server);
        server.hot_begin_handoff(42);
        assert!(call.await.is_none());

        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", "scoped".parse().unwrap());
        headers.insert("x-harness-sdk-tool-use-id", "sdk-tool-use".parse().unwrap());
        let reply = defer(&server.inner, "s", &headers).unwrap().1;
        assert_eq!(reply["handoff"], json!({"resend":"not_started","deploy_id":42,"keeper":"fixture-keeper"}));
        assert_eq!(server.hot_held_calls("s").await, ["sdk-tool-use"]);
        server.hot_set_admission(true);
        assert!(server.hot_held_calls("s").await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_call_runs_when_nobody_ends_the_switch() {
        let server = BridgeMcpServer::new();
        server.hot_block_session("s");
        let began = tokio::time::Instant::now();
        assert!(enter(&server.inner, Some("s")).await.is_some());
        assert_eq!(began.elapsed(), HOLD_LIMIT);
    }
}
