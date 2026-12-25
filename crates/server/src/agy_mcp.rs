//! The MCP server on loopback. The bridge processes call the tools of their session here (`bridge/mcp/harness-tools.mjs`), and
//! the windows of API sessions use its context tools. Tools run in the `SessionToolRunner` of the session.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use harness_runtime::actor::{BoxFuture, SessionActorHandle, ToolExecResult, ToolRunner};
use harness_types::features::{bridge_tool_definitions, effort_tool_schema, readonly_tool_allowed};
use harness_types::CallId;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::auth;
pub(crate) mod hot;
pub(crate) mod jobs;
pub(crate) use hot::HotMcpSession;
pub(crate) mod team;
use harness_providers::tool_activity::ToolActivity;

/// How long a stop waits for background jobs to end.
const JOB_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
const ALLOWED_MCP_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "glob",
    "grep",
    "bash",
    "subagent",
    "session_logs",
    "browser",
    "run_code",
    "report",
    "evidence_slice",
    "verify_targets",
    "patch_proof",
    "report_blocker",
    "report_safety_block",
];

pub(crate) mod window;

pub(crate) const DEFAULT_SUBAGENT_MAX_ROLLOVERS: u64 = 12;

pub(crate) fn advertise_subagent_rollover_budget(tools: &mut [Value], schema: &str) {
    if let Some(subagent) = tools.iter_mut().find(|tool| tool["name"] == "subagent") {
        subagent[schema]["properties"]["max_rollovers"] = json!({
            "type": "integer", "minimum": 0, "default": DEFAULT_SUBAGENT_MAX_ROLLOVERS,
            "description": "Hard cap on context rollovers in this subagent dispatch (default 12). Rollovers continue while windows record progress; two windows in a row without progress interrupt it with status paused."
        });
        subagent[schema]["properties"]["done_when"] = json!({
            "type": "string",
            "description": "Completion criteria carried across context windows; the subagent answers each as met, unmet or improvable."
        });
    }
}

type EffortHandler = Arc<dyn Fn(Value) -> BoxFuture<ToolExecResult> + Send + Sync>;

const MAX_SESSION_CATALOGS: usize = 16;

/// The tool catalogs of a session, the one used last at the end. A bridge asks for its catalog by the ID, so one that
/// is still in use must not make room for new ones.
#[derive(Default)]
struct BoundedCatalogs(Vec<(String, Arc<[Value]>)>);

impl BoundedCatalogs {
    fn get(&mut self, id: &str) -> Option<&Arc<[Value]>> {
        let at = self.0.iter().position(|(known, _)| known == id)?;
        let used = self.0.remove(at);
        self.0.push(used);
        self.0.last().map(|(_, tools)| tools)
    }

    fn insert(&mut self, id: String, tools: Arc<[Value]>) -> Arc<[Value]> {
        self.0.retain(|(known, _)| *known != id);
        if self.0.len() >= MAX_SESSION_CATALOGS {
            self.0.remove(0);
        }
        self.0.push((id, Arc::clone(&tools)));
        tools
    }

    fn get_or_insert_with(&mut self, id: String, make: impl FnOnce() -> Arc<[Value]>) -> Arc<[Value]> {
        match self.get(&id) {
            Some(existing) => Arc::clone(existing),
            None => self.insert(id, make()),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &Arc<[Value]>)> {
        self.0.iter().map(|(id, tools)| (id, tools))
    }

    fn replace_all(&mut self, items: impl IntoIterator<Item = (String, Arc<[Value]>)>) {
        self.0.clear();
        for (id, tools) in items {
            self.insert(id, tools);
        }
    }
}

#[derive(Clone)]
struct SessionMcpRegistration {
    session_id: String,
    effort_handler: Option<EffortHandler>,
    actor: Option<harness_runtime::actor::WeakSessionActorHandle>,
    window: Option<Arc<window::WindowTurn>>,
    api_window: Option<Arc<window::WindowTurn>>,
    image_store: Option<harness_store::Store>,
    vision: bool,
    team_root: bool,
    team_child: bool,
    team_lead: bool,
    team_dispatcher: Option<crate::Dispatcher>,
    team_job: Option<String>,
    token: String,
    scoped_token: Option<String>,
    workspace_root: PathBuf,
    tool_runner: Arc<dyn ToolRunner>,
    browser_enabled: bool,
    disable_subagent: bool,
    /// Session feature `enable_subagents=false`: no subagent/team tools (unlike `disable_subagent`, keeps native jobs).
    subagents_off: bool,
    skeletal_handoff: bool,
    keeper_bash_enabled: bool,
    is_subagent: bool,
    catalogs: Arc<Mutex<BoundedCatalogs>>,
    turn_cancel: Arc<Mutex<CancellationToken>>,
    activity: ToolActivity,
    turn_jobs: Option<Arc<jobs::TurnJobs>>,
    completed: Arc<Mutex<Vec<(CallId, String, ToolExecResult)>>>,
    hot_calls: Arc<Mutex<hot::Calls>>,
}

impl SessionMcpRegistration {
    fn window_access(&self) -> bool {
        self.is_subagent || self.tool_runner.readonly_tool_access().is_none()
    }

    fn automatic_window_access(&self) -> bool {
        // Delegations have their own rollover policy, independent of the parent's preset.
        (self.skeletal_handoff || self.is_subagent) && self.window_access()
    }

    fn mistake_trial_allowed(&self, opted_in: bool) -> bool {
        // Allowing dispatch does not turn the main executor into a child or team participant.
        opted_in
            && !self.is_subagent
            && !self.team_child
            && !self.team_lead
            && self.tool_runner.readonly_tool_access().is_none()
    }

    fn builtins(&self) -> Vec<Value> {
        let readonly = self.tool_runner.readonly_tool_access();
        bridge_tool_definitions(
            readonly.is_some(),
            self.browser_enabled,
            self.disable_subagent || self.subagents_off,
            readonly == Some(true),
        )
        .iter()
        .map(mcp_definition)
        .collect()
    }
}

#[derive(Clone)]
pub struct PinnedBridgeCatalog {
    pub id: String,
    pub tools: Arc<[Value]>,
}

fn mcp_definition(tool: &Value) -> Value {
    json!({
        "name": tool["name"],
        "description": tool["description"],
        "inputSchema": tool["parameters"],
    })
}

struct AgyMcpInner {
    sessions: Mutex<HashMap<String, SessionMcpRegistration>>,
    token_index: Mutex<HashMap<String, String>>,
    endpoint: Mutex<Option<String>>,
    server_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    hot_admission: Mutex<hot::Admission>,
    hot_deployer: Mutex<Option<hot::Deployer>>,
    start_lock: Mutex<()>,
    call_seq: AtomicU64,
    auto_after: std::time::Duration,
}

/// 进程内 loopback HTTP 服务端：把 MCP 工具调用转发给对应会话的 `ToolRunner`。
#[derive(Clone)]
pub struct AgyMcpServer {
    inner: Arc<AgyMcpInner>,
}

// Fetch's bad-port table (https://fetch.spec.whatwg.org/#port-blocking).
// On systems with a low dynamic port range, port 0 can allocate one of these.
const FETCH_BAD_PORTS: &[u16] = &[
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101, 102, 103, 104, 109,
    110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427, 465, 512, 513, 514, 515, 526, 530, 531,
    532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060,
    5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
];

fn bind_fetch_listener<L>(
    mut bind: impl FnMut() -> std::io::Result<(L, std::net::SocketAddr)>,
) -> std::io::Result<(L, std::net::SocketAddr)> {
    let mut rejected = Vec::new();
    loop {
        let (listener, addr) = bind()?;
        if FETCH_BAD_PORTS.binary_search(&addr.port()).is_err() {
            return Ok((listener, addr));
        }
        // Keep it bound through selection so the OS cannot return the same port.
        rejected.push(listener);
    }
}

impl Default for AgyMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyMcpServer {
    pub fn new() -> Self {
        Self::with_auto_background(jobs::auto_background_after())
    }

    fn with_auto_background(auto_after: std::time::Duration) -> Self {
        Self {
            inner: Arc::new(AgyMcpInner {
                sessions: Mutex::new(HashMap::new()),
                token_index: Mutex::new(HashMap::new()),
                endpoint: Mutex::new(None),
                server_task: Mutex::new(None),
                hot_admission: Mutex::new(hot::Admission::default()),
                hot_deployer: Mutex::new(None),
                start_lock: Mutex::new(()),
                call_seq: AtomicU64::new(1),
                auto_after,
            }),
        }
    }

    /// 确保回环服务器在 `127.0.0.1:0` 上已启动并返回完整 URL（如 `http://127.0.0.1:54321/mcp/tool`）。
    pub fn ensure_started(&self) -> Result<String, String> {
        self.start_at(None)
    }

    fn start_at(&self, pinned_port: Option<u16>) -> Result<String, String> {
        if let Some(ep) = self.inner.endpoint.lock().expect("endpoint").clone() {
            return Ok(ep);
        }
        let _guard = self.inner.start_lock.lock().expect("start_lock");
        if let Some(ep) = self.inner.endpoint.lock().expect("endpoint").clone() {
            return Ok(ep);
        }

        if pinned_port.is_some_and(|port| FETCH_BAD_PORTS.binary_search(&port).is_ok()) {
            return Err("invalid fixed MCP port".into());
        }
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| "tokio runtime not active for AgyMcpServer".to_owned())?;
        let (std_listener, addr) = bind_fetch_listener(|| {
            let listener = std::net::TcpListener::bind(("127.0.0.1", pinned_port.unwrap_or(0)))?;
            let addr = listener.local_addr()?;
            Ok((listener, addr))
        })
        .map_err(|e| format!("bind agy mcp loopback failed: {e}"))?;
        std_listener.set_nonblocking(true).map_err(|e| format!("set_nonblocking failed: {e}"))?;
        let ep = format!("http://{addr}/mcp/tool");

        let inner = Arc::clone(&self.inner);
        let _enter = rt.enter();
        let listener = tokio::net::TcpListener::from_std(std_listener)
            .map_err(|e| format!("tokio TcpListener::from_std failed: {e}"))?;
        let app = Router::new()
            .route("/mcp/tool", get(handle_mcp_catalog).post(handle_mcp_tool))
            .route("/mcp/window", axum::routing::post(window::handle))
            .route("/mcp/input-boundary", get(handle_input_boundary))
            .route("/mcp/team-updates", axum::routing::post(team::delivery))
            .layer(axum::middleware::from_fn_with_state(Arc::clone(&inner), hot::admit_request))
            .with_state(inner);
        let handle = rt.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        *self.inner.server_task.lock().expect("server_task") = Some(handle);
        *self.inner.endpoint.lock().expect("endpoint") = Some(ep.clone());
        Ok(ep)
    }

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
    #[cfg(test)]
    pub(crate) async fn input_waiting(&self, token: &str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        handle_input_boundary(State(self.inner.clone()), headers).await.unwrap().0["waiting"] == true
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

    /// fork 子代理原样复用父会话的目录（保证工具前缀逐字节一致，限制只在执行层做）。
    /// A fork child adopts the parent catalog verbatim; restrictions are enforced at execution time only.
    pub(crate) fn adopt_catalog(&self, session_id: &str, catalog: &PinnedBridgeCatalog) -> Result<(), String> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        reg.catalogs.lock().expect("mcp catalogs").insert(catalog.id.clone(), Arc::clone(&catalog.tools));
        Ok(())
    }

    pub(crate) fn pinned_catalog(&self, session_id: &str, id: &str) -> Option<PinnedBridgeCatalog> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let tools = sessions.get(session_id)?.catalogs.lock().expect("mcp catalogs").get(id).cloned()?;
        Some(PinnedBridgeCatalog { id: id.to_owned(), tools })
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

    /// 获取当前会话的 `(HARNESS_MCP_ENDPOINT, HARNESS_MCP_TOKEN)` 与工作区路径。
    pub fn session_env(&self, session_id: &str) -> Result<(String, String, PathBuf), String> {
        let endpoint = self.ensure_started()?;
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        Ok((endpoint, reg.token.clone(), reg.workspace_root.clone()))
    }

    /// Pin ordered bridge definitions for this request and its cache fork.
    /// Only the digest travels to the child environment (Windows process size limits).
    pub fn pin_tools(&self, session_id: &str, schema: &Value) -> Result<PinnedBridgeCatalog, String> {
        self.pin_tools_for_backend(session_id, schema, false)
    }

    pub(crate) fn pin_tools_for_backend(
        &self,
        session_id: &str,
        schema: &Value,
        supports_effort: bool,
    ) -> Result<PinnedBridgeCatalog, String> {
        self.pin_catalog(session_id, schema, supports_effort, false, false)
    }

    pub(crate) fn pin_turn_tools(
        &self,
        session_id: &str,
        schema: &Value,
        supports_effort: bool,
    ) -> Result<PinnedBridgeCatalog, String> {
        self.pin_catalog(session_id, schema, supports_effort, true, false)
    }

    pub(crate) fn pin_claude_turn_tools(
        &self,
        session_id: &str,
        schema: &Value,
        supports_effort: bool,
    ) -> Result<PinnedBridgeCatalog, String> {
        self.pin_catalog(session_id, schema, supports_effort, true, true)
    }

    fn pin_catalog(
        &self,
        session_id: &str,
        schema: &Value,
        supports_effort: bool,
        background: bool,
        rollover_budget: bool,
    ) -> Result<PinnedBridgeCatalog, String> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session_id).ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        let defs = schema["tools"].as_array().into_iter().flatten();
        let builtin_defs: Vec<_> = defs
            .clone()
            .filter(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|name| name != "effort" && !harness_tools::mcp::is_mcp_tool_name(name))
            })
            .collect();
        let mut tools = reg.builtins();
        // Honour the session surface instead of advertising classic workspace tools in compact mode.
        if !builtin_defs.is_empty() {
            let wanted: std::collections::HashSet<&str> =
                builtin_defs.iter().filter_map(|t| t["name"].as_str()).collect();
            tools.retain(|t| t["name"].as_str().is_some_and(|n| n == "run_code" || wanted.contains(n)));
            if reg.tool_runner.readonly_tool_access().is_none() {
                for def in &builtin_defs {
                    if let Some(name) = def["name"].as_str().filter(|n| matches!(*n, "verify_targets" | "patch_proof"))
                    {
                        if !tools.iter().any(|t| t["name"] == name) {
                            tools.push(mcp_definition(def));
                        }
                    }
                }
            }
        }
        // 会话工具面里的 run_code 说明（v2 范式、按开关追加的字段说明）要原样带进桥目录；
        // 否则固定内置定义会把它静默换回 v1。只读会话保留自己的说明。
        // Carry the session's run_code description (v2 text, feature notes) into the bridge catalog (readonly keeps its own text).
        let session_desc = schema["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["name"] == "run_code")
            .and_then(|t| t["description"].as_str());
        if let Some(desc) = session_desc {
            if reg.tool_runner.readonly_tool_access().is_none() {
                if let Some(rc) = tools.iter_mut().find(|t| t["name"] == "run_code") {
                    if rc["description"].as_str() != Some(desc) {
                        rc["description"] = json!(desc);
                    }
                }
            }
        }
        if reg.tool_runner.readonly_tool_access().is_none() {
            if supports_effort && reg.effort_handler.is_some() {
                let mut effort = effort_tool_schema();
                effort["description"] = json!("Set model/tier/thinking for the next model request (default duration: once). Use pinned for subsequent turns until changed.");
                effort["parameters"]["properties"]["duration"]["default"] = json!("once");
                tools.push(mcp_definition(&effort));
            }
            tools.extend(
                defs.filter(|tool| tool["name"].as_str().is_some_and(harness_tools::mcp::is_mcp_tool_name))
                    .map(mcp_definition),
            );
        }
        if background && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner()) {
            jobs::extend_catalog(&mut tools, "inputSchema");
        }
        if rollover_budget {
            advertise_subagent_rollover_budget(&mut tools, "inputSchema");
            if !reg.is_subagent
                && !reg.disable_subagent
                && reg.tool_runner.readonly_tool_access().is_none()
                && self.inner.hot_deployer.lock().expect("hot deployer").is_some()
            {
                tools.push(hot::deploy_tool_definition());
            }
        }
        if reg.team_root || reg.team_lead {
            team::extend_catalog(&mut tools, reg.team_lead, reg.team_child);
        }
        if reg.team_root || reg.team_child {
            tools.push(team::tool_definition(reg.team_child, reg.team_child && reg.team_lead));
        }
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize MCP catalog")).to_hex().to_string();
        let tools = reg.catalogs.lock().expect("mcp catalogs").get_or_insert_with(id.clone(), || tools.into());
        Ok(PinnedBridgeCatalog { id, tools })
    }

    /// The native codecs consume parameters; AGY pins the same tools as MCP inputSchema.
    pub(crate) fn bind_api_window(
        &self,
        sid: &str,
        schema: &mut Value,
        turn: window::WindowTurn,
        features: Option<&harness_types::HarnessFeatures>,
    ) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let Some(reg) = sessions.get_mut(sid) else { return };
        reg.window = None;
        let previous = reg.api_window.take();
        if !reg.automatic_window_access() || reg.actor.is_none() {
            return;
        }
        let mistake_trial = reg.mistake_trial_allowed(turn.mistake_trial());
        let turn = turn.with_mistake_trial(mistake_trial).with_in_turn(features, reg.is_subagent);
        if let Some(tools) = schema["tools"].as_array_mut() {
            window::extend_automatic(tools, "parameters", mistake_trial, true);
            reg.api_window = Some(match previous {
                Some(w) if w.same_api_turn(&turn) => w,
                Some(w) if w.api_run(turn.run()) => Arc::new(turn.inherit(&w)),
                _ => Arc::new(turn),
            });
        }
    }

    fn api_window_of(&self, sid: &str, run: &str) -> Option<(SessionMcpRegistration, Arc<window::WindowTurn>)> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(sid)?;
        let turn = reg.api_window.as_ref().filter(|w| w.api_run(run))?;
        Some((reg.clone(), Arc::clone(turn)))
    }

    pub(crate) fn api_boundary(
        &self,
        sid: &str,
        run: &str,
        boundary: harness_runtime::WindowBoundary,
    ) -> BoxFuture<Option<harness_runtime::WindowVerdict>> {
        let active = self.api_window_of(sid, run);
        Box::pin(async move {
            let (reg, turn) = active?;
            Some(turn.boundary(&reg, &boundary).await)
        })
    }

    pub(crate) fn api_switched(
        &self,
        sid: &str,
        run: &str,
        retained: Vec<(String, Value)>,
    ) -> BoxFuture<Option<String>> {
        let active = self.api_window_of(sid, run);
        Box::pin(async move {
            let (reg, turn) = active?;
            Some(turn.switched(&reg, &retained).await)
        })
    }

    pub(crate) fn api_tool(
        &self,
        sid: &str,
        run: &str,
        name: String,
        input: Value,
        cancel: CancellationToken,
        ordinary: Option<BoxFuture<ToolExecResult>>,
    ) -> BoxFuture<ToolExecResult> {
        let active = self.inner.sessions.lock().expect("mcp_sessions").get(sid).and_then(|reg| {
            let turn = reg.api_window.as_ref().filter(|w| w.api_run(run))?;
            Some((reg.clone(), Arc::clone(turn)))
        });
        let Some((mut reg, turn)) = active else {
            return ordinary.unwrap_or_else(|| Box::pin(async { jobs::failure("No active context window") }));
        };
        Box::pin(async move {
            reg.turn_cancel = Arc::new(Mutex::new(cancel));
            let mut result = match ordinary {
                Some(call) => call.await,
                None => turn.execute(&reg, &name, input.clone()).await,
            };
            // Keep receipts out of the JSON result and before actionable notes such as anti-slump advice.
            let receipts = turn.finish_tool(&name, input, &result, false).await;
            result
                .harness_notes
                .splice(..0, receipts.into_iter().map(|line| ("history".into(), format!("{name} {line}"))));
            result
        })
    }

    pub(crate) fn pin_agy_window(
        &self,
        sid: &str,
        base: PinnedBridgeCatalog,
        run: String,
        store: harness_store::Store,
        dispatcher: crate::Dispatcher,
        limit: Option<u64>,
        enable_mistake_notes: bool,
    ) -> (PinnedBridgeCatalog, Option<Arc<window::WindowTurn>>) {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let Some(reg) =
            sessions.get(sid).filter(|reg| reg.automatic_window_access() && (reg.actor.is_some() || reg.is_subagent))
        else {
            return (base, None);
        };
        let mistake_trial = reg.mistake_trial_allowed(enable_mistake_notes);
        let mut tools = base.tools.to_vec();
        window::extend_automatic(&mut tools, "inputSchema", mistake_trial, false);
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize MCP catalog")).to_hex().to_string();
        let tools = reg.catalogs.lock().expect("mcp catalogs").get_or_insert_with(id.clone(), || tools.into());
        let turn = window::WindowTurn::automatic(id.clone(), sid.to_owned(), run, store, dispatcher, limit)
            .with_mistake_trial(mistake_trial);
        (PinnedBridgeCatalog { id, tools }, Some(Arc::new(turn)))
    }

    pub(crate) fn pin_claude_window(
        &self,
        session: &str,
        base: &PinnedBridgeCatalog,
        enable_mistake_notes: bool,
    ) -> Option<(String, bool)> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions.get(session).filter(|r| r.actor.is_some() && r.window_access())?;
        let has_window = base.tools.iter().any(|t| t["name"] == "ledger_append");
        let has_mistake_trial = base.tools.iter().any(|t| t["name"] == window::MISTAKE_TOOL);
        let mistake_trial = reg.mistake_trial_allowed(enable_mistake_notes);
        if has_window && has_mistake_trial == mistake_trial {
            return Some((base.id.clone(), mistake_trial)); // Fork already has the exact SDK directory.
        }
        let mut tools: Vec<_> = base.tools.iter().filter(|t| t["name"] != window::MISTAKE_TOOL).cloned().collect();
        if !has_window {
            tools.extend(window::definitions());
        }
        if mistake_trial {
            tools.push(window::mistake_definition());
        }
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize SDK catalog")).to_hex().to_string();
        reg.catalogs.lock().expect("mcp catalogs").get_or_insert_with(id.clone(), || tools.into());
        Some((id, mistake_trial))
    }

    pub(crate) fn idle_claude_window(&self, session: &str) -> Option<Arc<window::WindowTurn>> {
        let (window, activity, tools) = {
            let sessions = self.inner.sessions.lock().expect("mcp_sessions");
            let reg = sessions.get(session)?;
            (reg.window.clone().filter(|w| !w.is_automatic())?, reg.activity.clone(), Arc::clone(&reg.tool_runner))
        };
        (!activity.is_active() && !tools.blocks_window_handoff()).then_some(window)
    }

    pub(crate) fn set_bridge_window(&self, session: &str, window: Option<Arc<window::WindowTurn>>) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session) {
            reg.window = window;
        }
    }

    #[cfg(test)]
    pub(crate) fn record_completed_for_test(&self, sid: &str, id: CallId, name: String, result: ToolExecResult) {
        self.inner.sessions.lock().unwrap().get(sid).unwrap().completed.lock().unwrap().push((id, name, result));
    }

    pub fn take_completed(&self, session_id: &str) -> Vec<(CallId, String, ToolExecResult)> {
        self.inner
            .sessions
            .lock()
            .expect("mcp_sessions")
            .get(session_id)
            .map(|r| {
                // The SDK step has retired: its adapter can no longer need a finished wire reply.
                hot::retire_finished(&r.hot_calls);
                std::mem::take(&mut *r.completed.lock().expect("completed tools"))
            })
            .unwrap_or_default()
    }

    pub(crate) fn set_tool_activity(&self, session: &str, activity: ToolActivity) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session) {
            reg.activity = activity;
        }
    }

    pub(crate) fn tool_activity(&self, session: &str) -> ToolActivity {
        self.inner
            .sessions
            .lock()
            .expect("mcp_sessions")
            .get(session)
            .map(|reg| reg.activity.clone())
            .unwrap_or_default()
    }

    #[allow(dead_code)]
    pub(crate) fn set_bridge_turn(
        &self,
        session: &str,
        run: String,
        parent: &CancellationToken,
        native: CancellationToken,
    ) {
        self.set_bridge_turn_with_control(session, run, parent, native, None);
    }

    pub(crate) fn set_bridge_turn_with_control(
        &self,
        session: &str,
        run: String,
        parent: &CancellationToken,
        native: CancellationToken,
        input_control: Option<Arc<harness_runtime::TurnInputControl>>,
    ) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session) {
            let mut index = self.inner.token_index.lock().expect("token_index");
            if let Some(old) = reg.scoped_token.take() {
                index.remove(&old);
            }
            reg.completed = Default::default();
            reg.hot_calls = Default::default();
            reg.turn_cancel = Arc::new(Mutex::new(native));
            reg.turn_jobs = Some(Arc::new(
                jobs::TurnJobs::new(run, parent)
                    .with_input_control(input_control)
                    .with_keeper_bash(reg.keeper_bash_enabled),
            ));
            reg.window = None;
            reg.api_window = None;
        }
    }

    pub(crate) fn bind_bridge_turn(
        &self,
        session: &str,
        run: String,
        parent: &CancellationToken,
        native: CancellationToken,
        scope: Option<(String, Arc<harness_runtime::TurnInputControl>)>,
    ) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session) {
            let mut index = self.inner.token_index.lock().expect("token_index");
            if let Some(old) = reg.scoped_token.take() {
                index.remove(&old);
            }
            if let Some((token, _)) = &scope {
                index.insert(token.clone(), session.to_owned());
                reg.scoped_token = Some(token.clone());
            }
            reg.completed = Default::default();
            reg.hot_calls = Default::default();
            reg.turn_cancel = Arc::new(Mutex::new(native));
            reg.turn_jobs = Some(Arc::new(
                jobs::TurnJobs::new(run, parent)
                    .with_input_control(scope.map(|(_, control)| control))
                    .with_keeper_bash(reg.keeper_bash_enabled),
            ));
            reg.window = None;
            reg.api_window = None;
        }
    }

    pub(crate) fn supports_native_jobs(&self, session: &str) -> bool {
        // Subagent registrations do not own native actor turns or their job notifications.
        self.inner.sessions.lock().expect("mcp_sessions").get(session).is_some_and(|reg| {
            !reg.disable_subagent && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner())
        })
    }

    fn jobs_of(&self, session: &str) -> Option<harness_tools::JobRegistry> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        sessions.get(session)?.tool_runner.bridge_job_registry()
    }

    pub(crate) fn wake_jobs(&self, session: &str) {
        if let Some(jobs) = self.jobs_of(session) {
            jobs.wake_notifications();
        }
    }

    pub(crate) fn has_background_jobs(&self, session: &str) -> bool {
        self.jobs_of(session).is_some_and(|jobs| !jobs.bridge_jobs_after(None).is_empty())
    }

    /// Stops the background jobs of a session, or only those of some runs, and waits for their end. Returns whether
    /// there were any. A job may ignore the stop, so the wait has a limit.
    pub(crate) async fn cancel_background(
        &self,
        session: &str,
        origins: Option<&std::collections::HashSet<String>>,
    ) -> crate::Result<bool> {
        let Some(jobs) = self.jobs_of(session) else { return Ok(false) };
        let ids = jobs.bridge_jobs_after(origins);
        let mut updates = jobs.subscribe();
        for id in &ids {
            jobs.cancel(id);
        }
        let running = || ids.iter().filter(|id| !jobs.is_settled(id)).count();
        let settled = async {
            while running() > 0 {
                let _ = updates.changed().await;
            }
        };
        if tokio::time::timeout(JOB_STOP_LIMIT, settled).await.is_err() {
            eprintln!("job cancellation deadline of session {session}: {} still running", running());
            return Err(crate::Error::rpc(-32006, "JOB_STOP_TIMEOUT"));
        }
        Ok(!ids.is_empty())
    }

    /// Keep tools/list available to an in-process keeper, but retire the run itself.
    pub(crate) fn retire_subagent_turn(&self, session: &str) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session).filter(|reg| reg.is_subagent) {
            hot::retire_finished(&reg.hot_calls);
            reg.turn_cancel.lock().expect("turn_cancel").cancel();
            reg.window = None;
            reg.api_window = None;
            reg.turn_jobs = None;
        }
    }

    /// 更新当前活跃回合的 `tool_cancel`（使 tools 在 Steer 宽限期内不提前被取消）。
    pub fn set_turn_cancel(&self, session_id: &str, cancel: CancellationToken) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session_id) {
            reg.completed = Default::default();
            reg.hot_calls = Default::default();
            reg.turn_jobs = None;
            if let Some(token) = reg.scoped_token.take() {
                self.inner.token_index.lock().expect("token_index").remove(&token);
            }
            reg.window = None;
            reg.api_window = None;
            reg.turn_cancel = Arc::new(Mutex::new(cancel));
        }
    }
}

#[derive(Clone, serde::Serialize, Deserialize)]
struct McpToolRequest {
    #[serde(alias = "name")]
    tool: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    call_id: Option<String>,
}

type McpHttpReply = (StatusCode, Json<Value>);

fn authorized_session(inner: &AgyMcpInner, headers: &HeaderMap) -> Result<SessionMcpRegistration, McpHttpReply> {
    let unauthorized =
        |output| (StatusCode::UNAUTHORIZED, Json(json!({"ok": false, "is_error": true, "output": output})));
    let token = headers
        .get("x-harness-mcp-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| unauthorized("MCP_UNAUTHORIZED: missing X-Harness-Mcp-Token"))?;
    let sid = inner
        .token_index
        .lock()
        .expect("token_index")
        .get(token)
        .cloned()
        .ok_or_else(|| unauthorized("MCP_UNAUTHORIZED: invalid or expired session token"))?;
    let sessions = inner.sessions.lock().expect("mcp_sessions");
    sessions
        .get(&sid)
        .filter(|r| r.scoped_token.as_deref().unwrap_or(&r.token) == token)
        .cloned()
        .ok_or_else(|| unauthorized("MCP_UNAUTHORIZED: session closed"))
}

async fn handle_input_boundary(
    State(inner): State<Arc<AgyMcpInner>>,
    headers: HeaderMap,
) -> Result<Json<Value>, McpHttpReply> {
    let reg = authorized_session(&inner, &headers)?;
    let control = reg.turn_jobs.as_ref().and_then(|turn| turn.input_control.as_ref());
    // A reported blocker also waits here without a queued input; pruning must not clear it.
    let blocked =
        reg.completed.lock().expect("completed tools").iter().any(|(_, _, result)| result.reported_stop().is_some());
    if !blocked && control.is_some_and(|control| control.state().waiting) {
        if let Some(actor) = reg.actor.as_ref().and_then(|actor| actor.upgrade()) {
            // The bridge gives up after a second; without an answer the waiting flag stands.
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), actor.drop_read_reports()).await;
        }
    }
    let state = control.map(|control| control.state());
    Ok(Json(json!({"waiting":state.is_some_and(|state| state.waiting && !state.hard_stopped)})))
}

async fn handle_mcp_catalog(
    State(inner): State<Arc<AgyMcpInner>>,
    headers: HeaderMap,
) -> Result<Json<Value>, McpHttpReply> {
    let reg = authorized_session(&inner, &headers)?;
    let id = headers.get("x-harness-mcp-catalog").and_then(|v| v.to_str().ok());
    let tools = match id {
        Some(id) => reg
            .catalogs
            .lock()
            .expect("mcp catalogs")
            .get(id)
            .cloned()
            .ok_or_else(|| (StatusCode::NOT_FOUND, Json(json!({"output": "MCP_CATALOG_NOT_FOUND"}))))?,
        None => reg.builtins().into(),
    };
    Ok(Json(json!({"tools": tools.as_ref()})))
}

async fn handle_mcp_tool(
    State(inner): State<Arc<AgyMcpInner>>,
    headers: HeaderMap,
    Json(req): Json<McpToolRequest>,
) -> McpHttpReply {
    let reg = match authorized_session(&inner, &headers) {
        Ok(reg) => reg,
        Err(reply) => return reply,
    };

    let key = headers.get("x-harness-mcp-call-key").and_then(|v| v.to_str().ok());
    if let Some(key) = key.filter(|_| reg.scoped_token.is_some() && hot::managed(&inner)) {
        let call_id = CallId::new(format!("mcp_{key}"));
        return hot::run_keyed_call(&inner, &reg, &headers, call_id, req).await;
    }
    execute_mcp_tool(&inner, &reg, &headers, req, None).await
}

async fn execute_mcp_tool(
    inner: &AgyMcpInner,
    reg: &SessionMcpRegistration,
    headers: &HeaderMap,
    req: McpToolRequest,
    stable_id: Option<CallId>,
) -> McpHttpReply {
    // Counted while open, so a steer can tell a run that is only generating from one that is running tools.
    // On non-scoped native bridges (AGY CLI), a queued user input also stops starting new tool calls cleanly.
    let agy_native_boundary = reg.scoped_token.is_none() && !reg.is_subagent;
    let open_call = match reg.turn_jobs.as_ref().and_then(|turn| turn.input_control.as_ref()) {
        Some(control) => {
            if agy_native_boundary {
                let state = control.state();
                if state.waiting && !state.steer && !state.hard_stopped {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "ok": false,
                            "is_error": true,
                            "output": "QUEUED_USER_INPUT_WAITING: A newer user message is queued and waiting. Do not start additional tool calls; conclude your reply concisely now so the queued message can be delivered immediately."
                        })),
                    );
                }
            }
            match control.open_tool_call() {
                Some(open) => Some(open),
                None => {
                    return (
                        StatusCode::OK,
                        Json(
                            json!({"ok":false,"is_error":true,"output":"NOT_STARTED: original run is no longer admitting tools"}),
                        ),
                    )
                }
            }
        }
        None => None,
    };
    let readonly = reg.tool_runner.readonly_tool_access();
    let external_tool = readonly.is_none()
        && harness_tools::mcp::is_mcp_tool_name(&req.tool)
        && reg.tool_runner.mcp_tools_schema().iter().any(|tool| tool["name"] == req.tool);
    let effort = reg.effort_handler.as_ref().filter(|_| {
        req.tool == "effort"
            && !reg.is_subagent
            && readonly.is_none()
            && headers.get("x-harness-mcp-catalog").and_then(|id| id.to_str().ok()).is_some_and(|id| {
                reg.catalogs
                    .lock()
                    .expect("mcp catalogs")
                    .get(id)
                    .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "effort"))
            })
    });
    let job_control = req.tool == "job" && readonly.is_none() && reg.turn_jobs.is_some();
    let window = reg
        .window
        .as_ref()
        .filter(|w| headers.get("x-harness-mcp-catalog").and_then(|v| v.to_str().ok()) == Some(w.catalog.as_str()));
    let window_tool = window.filter(|turn| {
        window::tool(&req.tool) && (req.tool != window::MISTAKE_TOOL || reg.mistake_trial_allowed(turn.mistake_trial()))
    });
    let team_tool = req.tool == "team" && (reg.team_root || reg.team_child);
    let deploy = hot::deployer_for(inner, reg, &req.tool, headers);
    if !(ALLOWED_MCP_TOOLS.contains(&req.tool.as_str())
        || external_tool
        || effort.is_some()
        || job_control
        || window_tool.is_some()
        || team_tool
        || deploy.is_some())
        || (req.tool == "browser" && !reg.browser_enabled)
        || (req.tool == "session_logs" && readonly != Some(true))
        || (!team_tool
            && !(reg.team_lead && req.tool == "subagent")
            && window_tool.is_none()
            && readonly.is_some_and(|logs| {
                !matches!(req.tool.as_str(), "run_code" | "report_blocker" | "report_safety_block")
                    && !readonly_tool_allowed(&req.tool, logs)
            }))
        || ((reg.disable_subagent || reg.subagents_off) && req.tool == "subagent")
    // 子代理也可调用 report / Subagents may call report as well.
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "is_error": true,
                "output": format!("CAPABILITY_UNSUPPORTED: tool '{}' is not exposed by harness MCP", req.tool)
            })),
        );
    }

    let call_id = if let Some(id) = stable_id {
        id
    } else {
        // Legacy/ordinary adapters use short-lived JSON-RPC ids, which are not call identities.
        let seq = inner.call_seq.fetch_add(1, Ordering::Relaxed);
        let nonce = match auth::random_secret() {
            Ok(nonce) => nonce,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"ok":false,"is_error":true,"output":"Could not allocate unique tool call identity"})),
                )
            }
        };
        CallId::new(format!("mcp_{nonce}_{}", req.call_id.unwrap_or_else(|| seq.to_string())))
    };
    let mut args = if req.arguments.is_null() { json!({}) } else { req.arguments };
    let cancel = reg.turn_cancel.lock().expect("turn_cancel").clone();
    let active = (req.tool != "job" || args["action"] == "wait").then(|| reg.activity.start());
    if reg.is_subagent && cancel.is_cancelled() {
        return (StatusCode::OK, Json(json!({"ok":false,"is_error":true,"output":"Subagent cancelled"})));
    }
    let history_input = window.map(|_| args.clone());
    let hint_batch = match window {
        Some(w) => w.hint_batch().await,
        None => None,
    };
    if let Some(batch) = &hint_batch {
        reg.tool_runner.on_behavior_gate_sdk_batch(batch);
    }
    let special = if let Some(deploy) = deploy {
        Some((hot::enqueue_deploy(deploy, &reg.session_id, &args).await, true))
    } else if team_tool {
        Some((team::execute(reg, args.clone()), true))
    } else if let Some(window) = window_tool {
        Some((window.execute(reg, &req.tool, args.clone()).await, true))
    } else if req.tool == "job" {
        let result = match reg.tool_runner.bridge_job_registry() {
            Some(registry) => {
                jobs::control_keyed_in_turn(
                    reg.image_store.as_ref(),
                    &reg.session_id,
                    &registry,
                    &args,
                    cancel.clone(),
                    reg.turn_jobs.as_ref().and_then(|turn| turn.input_control.as_deref()),
                    Some(&call_id),
                )
                .await
            }
            None => jobs::failure("Background jobs are unavailable"),
        };
        Some((result, true))
    } else {
        jobs::dispatch(
            reg.tool_runner.clone(),
            reg.turn_jobs.as_deref(),
            &call_id,
            &req.tool,
            &mut args,
            cancel.clone(),
            inner.auto_after,
        )
        .await
    };
    let was_special = special.as_ref().is_some_and(|(_, detached)| *detached);
    let mut exec_res = if let Some((result, _)) = special {
        result
    } else if let Some(set_effort) = effort {
        if cancel.is_cancelled() {
            ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("Turn cancelled") }
        } else {
            set_effort(args).await
        }
    } else {
        // A shell or script of a child runs as a job of its turn, so that a hot switch can take it over.
        let owned = req.tool == "subagent" || (reg.is_subagent && matches!(req.tool.as_str(), "bash" | "run_code"));
        match reg.turn_jobs.as_deref().filter(|_| owned) {
            Some(turn) => {
                reg.tool_runner.execute_in_turn(&turn.run_id(), call_id.clone(), req.tool.clone(), args, cancel).await
            }
            None => reg.tool_runner.execute(call_id.clone(), req.tool.clone(), args, cancel).await,
        }
    };
    drop(active);
    if !was_special && req.tool == "run_code" && exec_res.is_error && exec_res.output.contains("TIMEOUT") {
        let can_background = reg.turn_jobs.is_some()
            && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner());
        exec_res.output.push_str(if can_background {
            "\nThis is the hard timeout. For a shorter foreground wait without stopping execution, use foreground_wait_ms."
        } else {
            "\nThis is the hard timeout. Split longer work into shorter foreground calls."
        });
    }
    let mut content =
        match crate::runtime_bridge::tool_images::mcp_content(reg.image_store.as_ref(), &exec_res, reg.vision) {
            Ok(content) => content,
            Err(error) => vec![json!({"type":"text","text":format!("TOOL_IMAGE_DELIVERY_FAILED: {error}")})],
        };
    if let (Some(window), Some(batch)) = (window, hint_batch.as_ref()) {
        window.dedup_high_context_hint(batch, &exec_res, &mut content).await;
    }
    // Only the model's copy changes; `output`, history and replay keep the JSON.
    if req.tool == "run_code" {
        if let Some(text) =
            content.first().and_then(|block| block["text"].as_str()).and_then(harness_tools::run_code_model_text)
        {
            content[0]["text"] = json!(text);
        }
    }
    if let (Some(window), Some(input)) = (window, history_input) {
        for line in
            window.finish_tool(&req.tool, input, &exec_res, was_special && window_tool.is_none() && !team_tool).await
        {
            content.push(json!({"type":"text","text":line}));
        }
    }
    if reg.team_child && req.tool == "read" && !exec_res.is_error {
        if let Some(handle) = team::evidence_handle(reg, call_id.as_str()) {
            content.push(json!({"type":"text","text":handle}));
        }
    }
    if !was_special {
        reg.completed.lock().expect("completed tools").push((call_id, req.tool, exec_res.clone()));
        if exec_res.reported_stop().is_some() {
            if let Some(turn) = &reg.turn_jobs {
                if let Some(control) =
                    turn.input_control.as_ref().filter(|_| !reg.is_subagent && reg.scoped_token.is_some())
                {
                    // The Claude SDK reads this after receiving the tool results and yields at the batch boundary.
                    control.enqueue(false);
                } else {
                    // Legacy / AGY bridges stop the provider step without cancelling the owning actor turn.
                    turn.stop_provider_step();
                }
            } else {
                reg.turn_cancel.lock().expect("turn_cancel").cancel();
            }
        }
    }
    if agy_native_boundary {
        if let Some(turn) = &reg.turn_jobs {
            if let Some(control) = turn.input_control.as_ref() {
                let state = control.state();
                if state.waiting && !state.steer && !state.hard_stopped {
                    content.push(json!({
                        "type": "text",
                        "text": "[Harness] A newer user message is queued and waiting. Do not start additional tool calls; conclude this turn briefly now so the queued message can be delivered immediately."
                    }));
                }
            }
        }
        if let Some(open) = open_call {
            if open.finish_and_check_steered() {
                if let Some(turn) = &reg.turn_jobs {
                    turn.stop_provider_step();
                }
            }
        }
    } else {
        drop(open_call);
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": !exec_res.is_error,
            "is_error": exec_res.is_error,
            "output": exec_res.output,
            "content": content,
        })),
    )
}

pub(crate) fn command_summary(name: &str, args: &Value) -> Option<String> {
    let text = match name {
        "bash" | "h.bash" => args["cmd"].as_str(),
        "run_code" => args["code"].as_str(),
        _ => args["path"].as_str(),
    }?;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut chars = line.chars().filter(|c| !c.is_control());
    let mut summary: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() || text.lines().count() > 1 {
        summary.push('…');
    }
    Some(summary)
}

#[cfg(test)]
mod tests {
    #[test]
    fn mcp_listener_rebinds_when_fetch_would_reject_the_allocated_port() {
        use std::net::{Ipv4Addr, SocketAddr};
        let mut candidates = [1719, 5060, 10080, 5062, 30000].into_iter();
        let (chosen, addr) = bind_fetch_listener(|| {
            let port = candidates.next().expect("expected an allowed candidate");
            Ok((port, SocketAddr::from((Ipv4Addr::LOCALHOST, port))))
        })
        .unwrap();
        assert_eq!(chosen, 5062);
        assert_eq!(addr.port(), 5062);
        assert_eq!(candidates.next(), Some(30000));
    }

    use super::*;
    use harness_runtime::actor::{BoxFuture, ToolExecResult};

    #[derive(Default)]
    struct EchoToolRunner(Option<bool>);

    impl ToolRunner for EchoToolRunner {
        fn readonly_tool_access(&self) -> Option<bool> {
            self.0
        }

        fn execute(
            &self,
            call_id: CallId,
            name: String,
            input: Value,
            _cancel: CancellationToken,
        ) -> BoxFuture<ToolExecResult> {
            Box::pin(async move {
                if name == "report_blocker" {
                    return ToolExecResult::ok_readonly("ok")
                        .with_harness_note("report_blocker", input["summary"].as_str().unwrap());
                }
                if name == "report_safety_block" {
                    return ToolExecResult::ok_readonly("ok")
                        .with_harness_note("report_safety_block", input["reason"].as_str().unwrap());
                }
                ToolExecResult {
                    images: Vec::new(),
                    output: json!({"call_id": call_id.as_str(), "tool": name, "input": input}).to_string(),
                    is_error: false,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                    hot_files: Vec::new(),
                }
            })
        }
    }

    #[tokio::test]
    async fn hot_mcp_rebind_preserves_original_token_and_completed_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let dispatcher = crate::Dispatcher::new(store.clone()).unwrap();
        let first = AgyMcpServer::new();
        first.register_session("fixture", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
        let scope = "fixture-hot-token";
        let cancel = CancellationToken::new();
        first.bind_bridge_turn(
            "fixture",
            "run".into(),
            &cancel,
            cancel.clone(),
            Some((scope.into(), Arc::new(harness_runtime::TurnInputControl::default()))),
        );
        let features = harness_types::HarnessFeatures {
            tool_surface_mode: harness_types::ToolSurfaceMode::ClassicTools,
            ..harness_types::HarnessFeatures::ultra_saver()
        };
        let schema = harness_types::features::tool_surface_for_features(&features);
        let catalog = first.pin_claude_turn_tools("fixture", &schema, false).unwrap();
        assert!(catalog.tools.iter().any(|tool| tool["name"] == "read"));
        // Preserved even if the native batch already got its reply, since the host
        // still aggregates this result to close the same step.
        first.record_completed_for_test(
            "fixture",
            CallId::new("once"),
            "read".into(),
            ToolExecResult::ok_readonly("one result"),
        );
        let base = first.inner.sessions.lock().unwrap().get("fixture").unwrap().token.clone();
        let address = first.ensure_started().unwrap();
        let port = first.hot_port().unwrap();
        let target = format!("127.0.0.1:{port}");
        let list_request = format!(
            "GET /mcp/tool HTTP/1.1\r\nHost: {target}\r\nX-Harness-Mcp-Token: {scope}\r\nX-Harness-Mcp-Catalog: {}\r\nConnection: close\r\n\r\n",
            catalog.id,
        );
        let (status, before) = raw_http(&target, &list_request).await;
        assert_eq!(status, 200);
        first.set_hot_keeper_endpoint("fixture-keeper".into());
        first.hot_begin_handoff(42);
        first.hot_set_admission(false);
        let request = format!("POST /mcp/tool HTTP/1.1\r\nHost: {target}\r\nX-Harness-Mcp-Token: {scope}\r\nX-Harness-Mcp-Call-Key: never-admitted\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{}}");
        let (status, body) = raw_http(&target, &request).await;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(body.trim()).unwrap(),
            json!({
                "handoff":{"resend":"not_started","keeper":"fixture-keeper","deploy_id":42}
            })
        );
        let saved = first.snapshot_hot_session("fixture").await.unwrap();
        let saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        first.release_hot_listener().await.unwrap();

        let next = AgyMcpServer::new();
        let throwaway =
            next.register_session("fixture", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
        assert_ne!(base, throwaway);
        next.bind_bridge_turn(
            "fixture",
            "run".into(),
            &cancel,
            cancel.clone(),
            Some(("temporary-scope".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
        );
        next.bind_hot_listener(port).unwrap();
        assert_eq!(next.ensure_started().unwrap(), address);
        next.restore_hot_session("fixture", saved, store, dispatcher).unwrap();
        let request = r#"{"tool":"read","arguments":{}}"#;
        assert_eq!(raw_post(&target, scope, request).await.0, 503);
        next.hot_set_admission(true);
        let (status, after) = raw_http(&target, &list_request).await;
        assert_eq!(status, 200);
        assert_eq!(after, before, "the original SDK catalog must discover the same tools");
        assert_eq!(raw_post(&target, "temporary-scope", request).await.0, 401);
        assert_eq!(raw_post(&target, &throwaway, request).await.0, 401);
        assert_eq!(raw_post(&target, &base, request).await.0, 401);
        assert_eq!(raw_post(&target, scope, request).await.0, 200);
        let results = next.take_completed("fixture");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0.as_str(), "once");
        assert_eq!(results[0].2.output, "one result");
        next.shutdown();
    }

    #[tokio::test]
    async fn hot_mcp_deploy_uses_authenticated_claude_scope_even_with_fork_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let server = AgyMcpServer::new();
        let enqueues = Arc::new(Mutex::new(Vec::new()));
        let observed = enqueues.clone();
        server.set_hot_deployer(move |sid, path| {
            observed.lock().unwrap().push((sid, path));
            Box::pin(async { Ok(json!({"deploy_id":42,"status":"queued"})) })
        });
        let cancel = CancellationToken::new();
        server.register_session("owner", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
        server.bind_bridge_turn(
            "owner",
            "run".into(),
            &cancel,
            cancel.clone(),
            Some(("owner-scope".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
        );
        let catalog = server.pin_claude_turn_tools("owner", &json!({}), false).unwrap();
        assert!(catalog.tools.iter().any(|t| t["name"] == "deploy_hot"));
        let request = || {
            Json(McpToolRequest {
                tool: "deploy_hot".into(),
                arguments: json!({"release_dir":dir.path(),"session":"not-the-owner"}),
                call_id: None,
            })
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-catalog", catalog.id.parse().unwrap());
        headers.insert("x-harness-mcp-token", "owner-scope".parse().unwrap());
        let (code, response) = handle_mcp_tool(State(server.inner.clone()), headers.clone(), request()).await;
        assert_eq!(code, StatusCode::OK);
        assert!(response["output"].as_str().unwrap().contains("queued"));
        server.register_session("fork", dir.path().into(), Arc::new(EchoToolRunner::default())).unwrap();
        server.set_is_subagent("fork", true);
        server.bind_bridge_turn(
            "fork",
            "child-run".into(),
            &cancel,
            cancel.clone(),
            Some(("fork-scope".into(), Arc::new(harness_runtime::TurnInputControl::default()))),
        );
        server.adopt_catalog("fork", &catalog).unwrap();
        headers.insert("x-harness-mcp-token", "fork-scope".parse().unwrap());
        assert_eq!(handle_mcp_tool(State(server.inner.clone()), headers, request()).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(*enqueues.lock().unwrap(), [("owner".to_owned(), dir.path().to_owned())]);
    }

    async fn raw_post(addr: &str, token: &str, body_json: &str) -> (u16, String) {
        let req = format!(
            "POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_json}",
            body_json.len()
        );
        raw_http(addr, &req).await
    }

    async fn raw_http(addr: &str, req: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, body.to_owned())
    }

    #[tokio::test]
    async fn auto_background_keeps_the_same_execution_and_explicit_cancel_still_works() {
        struct LongTool {
            jobs: harness_tools::JobRegistry,
            launches: Arc<AtomicU64>,
            finish: Arc<tokio::sync::Notify>,
        }
        impl ToolRunner for LongTool {
            fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
                Some(self.jobs.clone())
            }
            fn execute(
                &self,
                _: CallId,
                name: String,
                args: Value,
                cancel: CancellationToken,
            ) -> BoxFuture<ToolExecResult> {
                let launches = self.launches.clone();
                let finish = self.finish.clone();
                Box::pin(async move {
                    let attempt = launches.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(args["timeout_ms"].as_u64().unwrap() > 600_000);
                    assert!(args.get("foreground_wait_ms").is_none() && args.get("background").is_none());
                    jobs::RUNNING_JOB.with(|job| job.progress.push(b"build started"));
                    tokio::select! {
                        _ = cancel.cancelled() => jobs::failure("worker cancelled"),
                        _ = finish.notified() => ToolExecResult::ok_readonly(format!("{name} result from launch {attempt}")),
                    }
                })
            }
        }
        let srv = AgyMcpServer::with_auto_background(std::time::Duration::from_millis(120));
        let temp = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(temp.path())).unwrap();
        store.write_with(|tx, _| {
            tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('work','.','.',0);
                INSERT INTO stream(id,kind) VALUES('jobs','session');
                INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                    VALUES('jobs','work','Jobs','test','m','{}','{}','{}','idle',0,0);
                INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                    VALUES('origin-bash','jobs',1,'med','test','m','medium','succeeded','{}','{}',0),
                          ('origin-run_code','jobs',1,'med','test','m','medium','succeeded','{}','{}',0);")?;
            Ok(())
        }).unwrap();
        let registry = harness_tools::JobRegistry::new(Some(store.clone()));
        registry.attach_session(harness_types::SessionId::new("jobs"), None);
        let runner = Arc::new(LongTool { jobs: registry, launches: Default::default(), finish: Default::default() });
        let token = srv.register_session("jobs", PathBuf::from("."), runner.clone()).unwrap();
        srv.set_image_delivery("jobs", Some(store.clone()), false);
        let schema = harness_types::features::tool_surface(harness_types::features::ToolSurfaceMode::Compact2);
        let catalog = srv.pin_turn_tools("jobs", &schema, false).unwrap();
        let run_code = catalog.tools.iter().find(|tool| tool["name"] == "run_code").unwrap();
        assert_eq!(run_code["inputSchema"]["properties"]["foreground_wait_ms"]["maximum"], 600_000);
        assert!(catalog
            .tools
            .iter()
            .any(|tool| tool["name"] == "job" && tool["inputSchema"]["properties"]["wait_ms"]["type"] == "integer"));
        let (url, _, _) = srv.session_env("jobs").unwrap();
        let addr = url.trim_start_matches("http://").trim_end_matches("/mcp/tool");
        let post = |request: Value| {
            let token = &token;
            async move {
                let (http, body) = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    raw_post(addr, token, &request.to_string()),
                )
                .await
                .unwrap();
                assert_eq!(http, 200, "{body}");
                serde_json::from_str::<Value>(&body).unwrap()
            }
        };
        let invoke = |request: Value| {
            let response = post(request);
            async move {
                let response = response.await;
                assert_eq!(response["ok"], true, "{response}");
                serde_json::from_str::<Value>(response["output"].as_str().unwrap()).unwrap()
            }
        };
        // Keep the omitted-field cases. A strict-schema caller also sends false alongside
        // a soft wait: that must use the supplied wait, not strict foreground or the default.
        for (name, wait, strict_schema) in
            [("bash", None, false), ("run_code", Some(60), false), ("run_code", Some(180), true)]
        {
            let parent = CancellationToken::new();
            let native = CancellationToken::new();
            srv.set_bridge_turn("jobs", format!("origin-{name}"), &parent, native.clone());
            let mut args = json!({"cmd":"build","code":"console.log('build')"});
            let should_cancel = name == "run_code";
            if let Some(ms) = wait {
                args["foreground_wait_ms"] = json!(ms);
            }
            if strict_schema {
                args["background"] = json!(false);
            }
            let result = invoke(json!({"tool":name,"arguments":args})).await;
            assert_eq!(result["background"], true);
            assert_eq!(result["foreground_timed_out"], true);
            assert_eq!(result["timed_out"], true);
            assert_eq!(result["promoted"], true);
            assert_eq!(result["detach_reason"], "foreground_timeout");
            assert_eq!(result["origin_run_id"], format!("origin-{name}"));
            assert_eq!(result["output_summary"], "build started");
            assert!(!srv.tool_activity("jobs").is_active(), "detached job must not pause another turn");
            assert!(result["elapsed_ms"].as_u64().unwrap() >= wait.unwrap_or(120));
            let id = result["job_id"].as_str().unwrap().to_owned();
            parent.cancel();
            native.cancel();
            srv.set_bridge_turn("jobs", format!("follow-{name}"), &CancellationToken::new(), CancellationToken::new());
            let status = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"status"}})).await;
            assert_eq!(status["job"]["state"], "running");
            let bounded = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"wait","wait_ms":1}})).await;
            assert_eq!(bounded["wait_timed_out"], true);
            assert_eq!(bounded["job"]["state"], "running");
            if should_cancel {
                let requested = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"cancel"}})).await;
                assert_eq!(requested["cancellation_requested"], true);
            }
            let request = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"wait"}}));
            let result = if should_cancel {
                request.await
            } else {
                let activity = srv.tool_activity("jobs");
                let observe = async {
                    tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        while !activity.is_active() {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap();
                    runner.finish.notify_one();
                };
                let (result, ()) = tokio::join!(request, observe);
                assert!(!activity.is_active());
                result
            };
            assert_eq!(result["job"]["state"], if should_cancel { "cancelled" } else { "succeeded" });
            assert_eq!(result["output"], if should_cancel { "worker cancelled" } else { "bash result from launch 1" });
            assert!(store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());
        }
        assert_eq!(runner.launches.load(Ordering::SeqCst), 3);
        let parent = CancellationToken::new();
        srv.set_bridge_turn("jobs", "origin-run_code".into(), &parent, CancellationToken::new());
        // A wait budget next to background:true is the auto-promoting foreground wait, not an error.
        assert!(jobs::dispatch(
            runner.clone(),
            None,
            &CallId::new("combo"),
            "run_code",
            &mut json!({"code":"return 'held'","background":true,"foreground_wait_ms":180}),
            CancellationToken::new(),
            std::time::Duration::from_millis(1)
        )
        .await
        .is_some_and(|(r, _)| !format!("{r:?}").contains("cannot be combined")));
        assert_eq!(runner.launches.load(Ordering::SeqCst), 3);
        let explicit = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            invoke(json!({"tool":"run_code",
            "arguments":{"code":"return 'held'","background":true}})),
        )
        .await
        .unwrap();
        assert_eq!(explicit["detach_reason"], "explicit");
        assert_eq!(explicit["timed_out"], false);
        assert_eq!(explicit["promoted"], false);
        let id = explicit["job_id"].as_str().unwrap();
        let wait_cancel = CancellationToken::new();
        let query = json!({"job_id":id,"action":"wait"});
        let pending = jobs::control(Some(&store), "jobs", &runner.jobs, &query, wait_cancel.clone());
        tokio::pin!(pending);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(pending.as_mut(), cx).is_pending()
            ))
            .await
        );
        wait_cancel.cancel();
        assert!(pending.await.is_error);
        assert_eq!(
            invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"status"}})).await["job"]["state"],
            "running"
        );
        assert_eq!(
            invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"cancel"}})).await["cancellation_requested"],
            true
        );
        assert_eq!(invoke(json!({"tool":"job","arguments":query})).await["job"]["state"], "cancelled");
        assert_eq!(runner.launches.load(Ordering::SeqCst), 4);

        let unavailable =
            Arc::new(LongTool { jobs: Default::default(), launches: Default::default(), finish: Default::default() });
        let turn = jobs::TurnJobs::new("origin-run_code".into(), &parent);
        for mut args in [
            json!({"background":true}),
            json!({"background":false,"foreground_wait_ms":1}),
            json!({"background":true,"foreground_wait_ms":1}),
            json!({"foreground_wait_ms":0}),
        ] {
            let (error, _) = jobs::dispatch(
                unavailable.clone(),
                Some(&turn),
                &CallId::new("invalid"),
                "run_code",
                &mut args,
                CancellationToken::new(),
                std::time::Duration::from_secs(300),
            )
            .await
            .unwrap();
            assert!(error.is_error, "{}", error.output);
        }
        for (runner, scope, available) in [
            (runner.clone(), None, false),
            (unavailable.clone(), Some(&turn), false),
            (runner.clone(), Some(&turn), true),
        ] {
            let mut args = json!({"background":false,"timeout_ms":600001});
            let (error, _) = jobs::dispatch(
                runner,
                scope,
                &CallId::new("over-limit"),
                "run_code",
                &mut args,
                CancellationToken::new(),
                std::time::Duration::from_secs(300),
            )
            .await
            .unwrap();
            assert!(error.is_error);
            assert_eq!(error.output.contains("background:true"), available, "{}", error.output);
            if !available {
                assert!(error.output.contains("split the work"), "{}", error.output);
            }
        }
        assert_eq!(unavailable.launches.load(Ordering::SeqCst), 0);
        srv.shutdown();
    }

    fn bg_store(origins: &[&str]) -> (tempfile::TempDir, harness_store::Store) {
        let temp = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(temp.path())).unwrap();
        let runs = origins
            .iter()
            .map(|o| format!("('{o}','jobs',1,'med','test','m','medium','succeeded','{{}}','{{}}',0)"))
            .collect::<Vec<_>>()
            .join(",");
        store.write_with(move |tx, _| {
            tx.execute_batch(&format!("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('work','.','.',0);
                INSERT INTO stream(id,kind) VALUES('jobs','session');
                INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                    VALUES('jobs','work','Jobs','test','m','{{}}','{{}}','{{}}','idle',0,0);
                INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                    VALUES {runs};"))?;
            Ok(())
        }).unwrap();
        (temp, store)
    }

    struct HangingTool {
        jobs: harness_tools::JobRegistry,
        honor_cancel: bool,
    }
    impl ToolRunner for HangingTool {
        fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
            Some(self.jobs.clone())
        }
        fn execute(&self, _: CallId, _: String, _: Value, cancel: CancellationToken) -> BoxFuture<ToolExecResult> {
            let honor = self.honor_cancel;
            Box::pin(async move {
                if honor {
                    cancel.cancelled().await;
                    jobs::failure("cancelled")
                } else {
                    let _program = jobs::RUNNING_JOB.with(|job| job.execution.start_until(std::time::Instant::now()));
                    std::future::pending().await
                }
            })
        }
    }

    #[tokio::test]
    async fn background_run_code_lifetime_watchdog_times_out_a_job_that_ignores_cancel() {
        let (_temp, store) = bg_store(&["origin-hang"]);
        let registry = harness_tools::JobRegistry::new(Some(store.clone()));
        registry.attach_session(harness_types::SessionId::new("jobs"), None);
        let runner = Arc::new(HangingTool { jobs: registry, honor_cancel: false });
        let parent = CancellationToken::new();
        let turn = jobs::TurnJobs::new("origin-hang".into(), &parent);
        let mut args = json!({"code":"await h.bash('sleep 999')","background":true,"timeout_ms":100});
        let (receipt, detached) = jobs::dispatch(
            runner.clone(),
            Some(&turn),
            &CallId::new("hang"),
            "run_code",
            &mut args,
            CancellationToken::new(),
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(detached && !receipt.is_error, "{}", receipt.output);
        let id = serde_json::from_str::<Value>(&receipt.output).unwrap()["job_id"].as_str().unwrap().to_owned();
        let query = json!({"job_id":id,"action":"wait"});
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            jobs::control(Some(&store), "jobs", &runner.jobs, &query, CancellationToken::new()),
        )
        .await
        .unwrap();
        let result: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(result["job"]["state"], "timed_out", "{result}");
        assert!(result.to_string().contains("lifetime limit"), "{result}");
        assert!(runner.jobs.is_settled(&harness_types::JobId::new(&id)));
        assert!(store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());
    }

    #[tokio::test]
    async fn cancel_background_stops_only_jobs_of_the_stopped_run() {
        let (_temp, store) = bg_store(&["origin-a", "origin-b"]);
        let registry = harness_tools::JobRegistry::new(Some(store.clone()));
        registry.attach_session(harness_types::SessionId::new("jobs"), None);
        let runner = Arc::new(HangingTool { jobs: registry, honor_cancel: true });
        let srv = AgyMcpServer::new();
        srv.register_session("jobs", PathBuf::from("."), runner.clone()).unwrap();
        let parent = CancellationToken::new();
        let mut ids = Vec::new();
        for origin in ["origin-a", "origin-b"] {
            let turn = jobs::TurnJobs::new(origin.into(), &parent);
            let mut args = json!({"code":"await h.bash('sleep 999')","background":true});
            let (receipt, _) = jobs::dispatch(
                runner.clone(),
                Some(&turn),
                &CallId::new(format!("call-{origin}")),
                "run_code",
                &mut args,
                CancellationToken::new(),
                std::time::Duration::from_secs(300),
            )
            .await
            .unwrap();
            ids.push(harness_types::JobId::new(
                serde_json::from_str::<Value>(&receipt.output).unwrap()["job_id"].as_str().unwrap(),
            ));
        }
        let only_a = std::collections::HashSet::from(["origin-a".to_owned()]);
        assert!(srv.cancel_background("jobs", Some(&only_a)).await.unwrap());
        assert_eq!(runner.jobs.get(&ids[0]).unwrap().state, harness_tools::JobState::Cancelled);
        assert_eq!(runner.jobs.get(&ids[1]).unwrap().state, harness_tools::JobState::Running);
        assert!(srv.cancel_background("jobs", None).await.unwrap());
        assert_eq!(runner.jobs.get(&ids[1]).unwrap().state, harness_tools::JobState::Cancelled);
    }

    #[tokio::test]
    async fn pinned_catalog_includes_session_run_code_feature_notes() {
        let srv = AgyMcpServer::new();
        srv.register_session("extras", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        let desc = |features: &harness_types::HarnessFeatures| {
            let pinned =
                srv.pin_tools("extras", &harness_types::features::tool_surface_for_features(features)).unwrap();
            pinned.tools.iter().find(|t| t["name"] == "run_code").unwrap()["description"].as_str().unwrap().to_owned()
        };
        let base = harness_types::HarnessFeatures::ultra_saver();
        assert_eq!(desc(&base), harness_types::features::RUN_CODE_DESCRIPTION.trim_end());
        // Feature notes reach the pinned bridge catalog too.
        let mut extras = base.clone();
        extras.receipt_facts = true;
        extras.targeted_verify = true;
        let with_notes = desc(&extras);
        assert!(with_notes.starts_with(&desc(&base)));
        assert!(with_notes.contains("receipt_facts") && with_notes.contains("h.verify_targets"));
    }

    #[tokio::test]
    async fn ultra_team_fork_keeps_sealed_catalog_and_rejects_team_actions() {
        let srv = AgyMcpServer::new();
        srv.register_session("root", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        let token = srv.register_session("fork", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        srv.set_disable_subagent("fork", true);
        srv.set_is_subagent("fork", true);
        let surface =
            harness_types::features::tool_surface_for_features(&harness_types::HarnessFeatures::ultra_saver());
        srv.set_team_access("root", true, false, false);
        let team = srv.pin_claude_turn_tools("root", &surface, false).unwrap();
        assert!(team.tools.iter().any(|tool| tool["name"] == "team"));
        assert!(team
            .tools
            .iter()
            .any(|tool| tool["name"] == "subagent" && tool["inputSchema"]["properties"]["team_card"].is_object()));

        srv.adopt_catalog("fork", &team).unwrap();
        let fork = srv.pinned_catalog("fork", &team.id).unwrap();
        assert_eq!(fork.id, team.id);
        assert!(Arc::ptr_eq(&fork.tools, &team.tools));
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        headers.insert("x-harness-mcp-catalog", fork.id.parse().unwrap());
        let Json(catalog) = handle_mcp_catalog(State(srv.inner.clone()), headers.clone()).await.unwrap();
        assert_eq!(serde_json::to_vec(&catalog["tools"]).unwrap(), serde_json::to_vec(&team.tools.as_ref()).unwrap());

        for (tool, arguments) in [
            ("team", json!({"action":"read"})),
            ("subagent", json!({"context":"fresh","task":"synthetic nested dispatch","team_card":{}})),
        ] {
            let (status, Json(result)) = handle_mcp_tool(
                State(srv.inner.clone()),
                headers.clone(),
                Json(McpToolRequest { tool: tool.into(), arguments, call_id: None }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(result["output"].as_str().unwrap().contains("CAPABILITY_UNSUPPORTED"));
        }
    }

    #[tokio::test]
    async fn report_blocker_stops_native_step_after_recording_the_ok_result() {
        let srv = AgyMcpServer::new();
        let base_token =
            srv.register_session("blocked", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        for sdk in [false, true] {
            let actor_cancel = CancellationToken::new();
            let provider_cancel = actor_cancel.child_token();
            let control = Arc::new(harness_runtime::TurnInputControl::default());
            let token = if sdk { "scoped-blocker" } else { &base_token };
            srv.bind_bridge_turn(
                "blocked",
                "run".into(),
                &provider_cancel,
                CancellationToken::new(),
                sdk.then(|| (token.to_owned(), control.clone())),
            );
            let mut headers = HeaderMap::new();
            headers.insert("x-harness-mcp-token", token.parse().unwrap());
            let (status, Json(result)) = handle_mcp_tool(
                State(srv.inner.clone()),
                headers.clone(),
                Json(McpToolRequest {
                    tool: "report_blocker".into(),
                    arguments: json!({"summary": "No input"}),
                    call_id: None,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(result["ok"], true);
            assert_eq!(result["output"], "ok");
            assert!(!actor_cancel.is_cancelled());
            assert_eq!(provider_cancel.is_cancelled(), !sdk);
            if sdk {
                let Json(boundary) = handle_input_boundary(State(srv.inner.clone()), headers).await.unwrap();
                assert_eq!(boundary["waiting"], true);
            }
            let completed = srv.take_completed("blocked");
            assert_eq!(completed[0].2.reported_blocker(), Some("No input"));
        }
    }

    #[tokio::test]
    async fn subagents_feature_off_hides_and_rejects_subagent_tool() {
        let mut classic = harness_types::HarnessFeatures::ultra_saver();
        classic.tool_surface_mode = harness_types::features::ToolSurfaceMode::ClassicTools;
        let srv = AgyMcpServer::new();
        let token = srv.register_session("s", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        let names = |pinned: &PinnedBridgeCatalog| {
            pinned.tools.iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        let on = srv.pin_tools("s", &harness_types::features::tool_surface_for_features(&classic)).unwrap();
        assert!(names(&on).contains(&"subagent".to_owned()));
        srv.set_subagents_enabled("s", false);
        classic.enable_subagents = false;
        let off = srv.pin_tools("s", &harness_types::features::tool_surface_for_features(&classic)).unwrap();
        assert!(!names(&off).contains(&"subagent".to_owned()));
        assert!(names(&off).contains(&"run_code".to_owned()));
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        let (status, _) = handle_mcp_tool(
            State(srv.inner.clone()),
            headers,
            Json(McpToolRequest {
                tool: "subagent".into(),
                arguments: json!({"task":"x","context":"fresh"}),
                call_id: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A long session changes its models often. The catalog that a bridge still uses must stay.
    #[test]
    fn a_catalog_in_use_outlives_the_ones_that_nobody_asks_for() {
        let mut catalogs = BoundedCatalogs::default();
        let catalog = |name: &str| -> Arc<[Value]> { Arc::from(vec![json!({"name": name})]) };
        catalogs.insert("a".into(), catalog("asked by its ID"));
        catalogs.insert("b".into(), catalog("built again"));
        for n in 0..3 * MAX_SESSION_CATALOGS {
            catalogs.insert(format!("other {n}"), catalog("other"));
            assert_eq!(catalogs.get("a").unwrap()[0]["name"], "asked by its ID");
            assert_eq!(catalogs.get_or_insert_with("b".into(), || catalog("lost"))[0]["name"], "built again");
        }
        assert_eq!(catalogs.iter().count(), MAX_SESSION_CATALOGS);
    }

    #[tokio::test]
    async fn catalog_matches_shared_schema_and_applies_session_capabilities() {
        let srv = AgyMcpServer::new();
        let token = srv.register_session("writable", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        let auth = |token: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-harness-mcp-token", token.parse().unwrap());
            headers
        };
        let Json(unpinned) = handle_mcp_catalog(State(srv.inner.clone()), auth(&token)).await.unwrap();
        let fixture: Value = serde_json::from_str(
            &include_str!("../../../bridge/mcp/fixtures/tools-list-no-catalog.json")
                .replace("<<HOST_COMMANDS>>", harness_types::features::RUN_CODE_HOST_NOTE),
        )
        .unwrap();
        assert_eq!(unpinned, fixture["result"]);

        srv.set_browser_enabled("writable", false);
        srv.set_disable_subagent("writable", true);
        let required =
            harness_types::features::tool_surface_for_features(&harness_types::HarnessFeatures::ultra_saver());
        let pinned = srv.pin_tools("writable", &required).unwrap();
        let mut headers = auth(&token);
        headers.insert("x-harness-mcp-catalog", pinned.id.parse().unwrap());
        let Json(filtered) = handle_mcp_catalog(State(srv.inner.clone()), headers.clone()).await.unwrap();
        let tools = filtered["tools"].as_array().unwrap();
        // Compact mode does not expose legacy workspace tools.
        assert_eq!(
            tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["report_blocker", "report_safety_block", "run_code", "report"]
        );
        let mut classic_features = harness_types::HarnessFeatures::ultra_saver();
        classic_features.tool_surface_mode = harness_types::features::ToolSurfaceMode::ClassicTools;
        let classic =
            srv.pin_tools("writable", &harness_types::features::tool_surface_for_features(&classic_features)).unwrap();
        assert_eq!(
            classic.tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
            [
                "read",
                "edit",
                "write",
                "grep",
                "bash",
                "glob",
                "report_blocker",
                "report_safety_block",
                "run_code",
                "report"
            ]
        );
        for tool in tools
            .iter()
            .chain(classic.tools.iter())
            .filter(|t| !matches!(t["name"].as_str(), Some("report" | "report_blocker" | "report_safety_block")))
        {
            assert!(tool["inputSchema"]["properties"]["rationale"]["minLength"].is_null());
            assert_eq!(tool["inputSchema"]["properties"]["rationale"]["type"], "string");
            assert!(!tool["inputSchema"]["required"]
                .as_array()
                .is_some_and(|fields| fields.contains(&json!("rationale"))));
        }
        let report_tool = tools.iter().find(|t| t["name"] == "report").unwrap();
        assert!(report_tool["inputSchema"]["properties"].get("rationale").is_none());
        let rc_tool = tools.iter().find(|t| t["name"] == "run_code").unwrap();
        assert_eq!(rc_tool["inputSchema"], required["tools"][0]["parameters"]);
        assert_eq!(rc_tool["description"], required["tools"][0]["description"]);

        let readonly =
            srv.register_session("readonly", PathBuf::from("."), Arc::new(EchoToolRunner(Some(false)))).unwrap();
        headers.insert("x-harness-mcp-token", readonly.parse().unwrap());
        assert_eq!(handle_mcp_catalog(State(srv.inner.clone()), headers).await.unwrap_err().0, StatusCode::NOT_FOUND);
        let Json(catalog) = handle_mcp_catalog(State(srv.inner.clone()), auth(&readonly)).await.unwrap();
        let tools = catalog["tools"].as_array().unwrap();
        assert_eq!(
            tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["read", "grep", "glob", "report_blocker", "report_safety_block", "run_code"]
        );
        assert!(!tools.last().unwrap()["description"].as_str().unwrap().contains("h.session_logs"));
    }

    #[tokio::test]
    async fn retiring_subagent_revokes_tools_but_preserves_the_pinned_keeper_catalog() {
        let srv = AgyMcpServer::new();
        let sid = "keep-child";
        let token = srv.register_session(sid, PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        srv.set_is_subagent(sid, true);
        let catalog = srv.pin_tools(sid, &json!({})).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        headers.insert("x-harness-mcp-catalog", catalog.id.parse().unwrap());
        let before = authorized_session(&srv.inner, &headers).unwrap();
        srv.retire_subagent_turn(sid);
        assert!(before.turn_cancel.lock().unwrap().is_cancelled());
        let Json(list) = handle_mcp_catalog(State(srv.inner.clone()), headers.clone()).await.unwrap();
        assert_eq!(list["tools"], json!(catalog.tools.as_ref()));
        let (_, Json(denied)) = handle_mcp_tool(
            State(srv.inner.clone()),
            headers.clone(),
            Json(McpToolRequest { tool: "read".into(), arguments: json!({"path":"not-needed"}), call_id: None }),
        )
        .await;
        assert_eq!(denied["output"], "Subagent cancelled");
        srv.unregister_session(sid);
        assert_eq!(
            handle_mcp_catalog(State(srv.inner.clone()), headers).await.unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn loopback_rejects_bad_token_and_forwards_allowed_tool() {
        let srv = AgyMcpServer::new();
        let tok = srv.register_session("s1", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
        let (ep, tok2, _) = srv.session_env("s1").unwrap();
        assert_eq!(tok, tok2);
        let addr = ep.strip_prefix("http://").unwrap().strip_suffix("/mcp/tool").unwrap();

        let (st1, _) = raw_post(addr, "wrong-token", r#"{"tool":"read","arguments":{"path":"a.txt"}}"#).await;
        assert_eq!(st1, 401);

        let (st2, body2) = raw_post(addr, &tok, r#"{"tool":"read","arguments":{"path":"Cargo.toml"}}"#).await;
        assert_eq!(st2, 200);
        let body: Value = serde_json::from_str(body2.trim()).unwrap();
        assert_eq!(body["ok"], true);
        assert!(body["output"].as_str().unwrap().contains("Cargo.toml"));
        let (_, a) = raw_post(addr, &tok, r#"{"tool":"read","call_id":"2","arguments":{"path":"a"}}"#).await;
        let (_, b) = raw_post(addr, &tok, r#"{"tool":"read","call_id":"2","arguments":{"path":"b"}}"#).await;
        let parse = |s: &str| {
            let v: Value = serde_json::from_str(s.trim()).unwrap();
            serde_json::from_str::<Value>(v["output"].as_str().unwrap()).unwrap()["call_id"].clone()
        };
        assert_ne!(parse(&a), parse(&b), "MCP-local request ids must not merge persistent cards across turns");
    }
}
