//! W14 共享 MCP 工具 loopback 端点（仅供 `bridge/mcp/harness-tools.mjs` 经本机回环调用）。
//! 所有工具执行复用 `SessionToolRunner`（同一 PermissionManager 审批、ToolGateway 沙箱与快照、file_change 记录）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use harness_runtime::actor::{ToolRunner, ToolExecResult};
use harness_types::CallId;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::auth;

const ALLOWED_MCP_TOOLS: &[&str] = &["read", "write", "edit", "glob", "grep", "bash", "subagent", "session_logs", "browser"];

#[derive(Clone)]
struct SessionMcpRegistration {
    image_store: Option<harness_store::Store>,
    vision: bool,
    token: String,
    workspace_root: PathBuf,
    tool_runner: Arc<dyn ToolRunner>,
    readonly: bool,
    browser_enabled: bool,
    disable_subagent: bool,
    allow_session_logs: bool,
    catalogs: Arc<Mutex<HashMap<String, Arc<[Value]>>>>,
    turn_cancel: Arc<Mutex<CancellationToken>>,
    completed: Arc<Mutex<Vec<(CallId, String, ToolExecResult)>>>,
}

struct AgyMcpInner {
    sessions: Mutex<HashMap<String, SessionMcpRegistration>>,
    token_index: Mutex<HashMap<String, String>>,
    endpoint: Mutex<Option<String>>,
    server_task: Mutex<Option<tokio::task::AbortHandle>>,
    start_lock: Mutex<()>,
    call_seq: AtomicU64,
}

/// 进程内 loopback HTTP 服务端：把 MCP 工具调用转发给对应会话的 `ToolRunner`。
#[derive(Clone)]
pub struct AgyMcpServer {
    inner: Arc<AgyMcpInner>,
}

impl Default for AgyMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyMcpServer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AgyMcpInner {
                sessions: Mutex::new(HashMap::new()),
                token_index: Mutex::new(HashMap::new()),
                endpoint: Mutex::new(None),
                server_task: Mutex::new(None),
                start_lock: Mutex::new(()),
                call_seq: AtomicU64::new(1),
            }),
        }
    }

    /// 确保回环服务器在 `127.0.0.1:0` 上已启动并返回完整 URL（如 `http://127.0.0.1:54321/mcp/tool`）。
    pub fn ensure_started(&self) -> Result<String, String> {
        if let Some(ep) = self.inner.endpoint.lock().expect("endpoint").clone() {
            return Ok(ep);
        }
        let _guard = self.inner.start_lock.lock().expect("start_lock");
        if let Some(ep) = self.inner.endpoint.lock().expect("endpoint").clone() {
            return Ok(ep);
        }

        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| "tokio runtime not active for AgyMcpServer".to_owned())?;
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("bind agy mcp loopback failed: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking failed: {e}"))?;
        let addr = std_listener
            .local_addr()
            .map_err(|e| format!("local_addr failed: {e}"))?;
        let ep = format!("http://{addr}/mcp/tool");

        let inner = Arc::clone(&self.inner);
        let _enter = rt.enter();
        let listener = tokio::net::TcpListener::from_std(std_listener)
            .map_err(|e| format!("tokio TcpListener::from_std failed: {e}"))?;
        let app = Router::new()
            .route("/mcp/tool", get(handle_mcp_catalog).post(handle_mcp_tool))
            .with_state(inner);
        let handle = rt.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        *self.inner.server_task.lock().expect("server_task") = Some(handle.abort_handle());
        *self.inner.endpoint.lock().expect("endpoint") = Some(ep.clone());
        Ok(ep)
    }

    /// 为会话注册 MCP loopback 访问凭证（若已注册则更新 tool_runner/workspace_root 并复用 token）。
    pub fn register_session(
        &self,
        session_id: &str,
        workspace_root: PathBuf,
        tool_runner: Arc<dyn ToolRunner>,
    ) -> String {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(existing) = sessions.get_mut(session_id) {
            existing.workspace_root = workspace_root;
            existing.tool_runner = tool_runner;
            return existing.token.clone();
        }
        let token = auth::random_secret()
            .unwrap_or_else(|_| format!("mcp_tok_{}_{}", session_id, self.inner.call_seq.fetch_add(1, Ordering::Relaxed)));
        self.inner
            .token_index
            .lock()
            .expect("token_index")
            .insert(token.clone(), session_id.to_owned());
        sessions.insert(
            session_id.to_owned(),
            SessionMcpRegistration {
                image_store: None,
                vision: false,
                token: token.clone(),
                workspace_root,
                tool_runner,
                readonly: false,
                browser_enabled: true,
                disable_subagent: false,
                allow_session_logs: false,
                catalogs: Default::default(),
                turn_cancel: Arc::new(Mutex::new(CancellationToken::new())),
                completed: Default::default(),
            },
        );
        token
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
        }
    }

    /// 会话关闭或归档时注销凭证，阻止旧 token 继续调用工具。
    pub fn browser_enabled(&self, session_id: &str) -> bool {
        self.inner.sessions.lock().expect("mcp_sessions").get(session_id).is_some_and(|r| r.browser_enabled && !r.readonly)
    }
    pub fn set_image_delivery(&self,session:&str,store:Option<harness_store::Store>,vision:bool){if let Some(reg)=self.inner.sessions.lock().expect("sessions").get_mut(session){reg.image_store=store;reg.vision=vision;}}
    pub fn set_browser_enabled(&self, session_id: &str, enabled: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) { reg.browser_enabled = enabled; }
    }
    pub fn set_readonly(&self, session_id: &str, readonly: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.readonly = readonly;
        }
    }

    pub fn set_disable_subagent(&self, session_id: &str, disable: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.disable_subagent = disable;
        }
    }

    pub fn set_allow_session_logs(&self, session_id: &str, allow: bool) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session_id) {
            reg.allow_session_logs = allow;
        }
    }

    pub fn unregister_session(&self, session_id: &str) {
        let removed = self
            .inner
            .sessions
            .lock()
            .expect("mcp_sessions")
            .remove(session_id);
        if let Some(reg) = removed {
            reg.turn_cancel.lock().expect("turn_cancel").cancel();
            self.inner
                .token_index
                .lock()
                .expect("token_index")
                .remove(&reg.token);
        }
    }

    /// 获取当前会话的 `(HARNESS_MCP_ENDPOINT, HARNESS_MCP_TOKEN)` 与工作区路径。
    pub fn session_env(&self, session_id: &str) -> Result<(String, String, PathBuf), String> {
        let endpoint = self.ensure_started()?;
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions
            .get(session_id)
            .ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        Ok((endpoint, reg.token.clone(), reg.workspace_root.clone()))
    }

    /// Pin the actor's ordered MCP definitions for this native request and its cache fork.
    /// Only the digest travels in the MCP env (Windows process arguments have a size limit).
    /// Identical catalogs deduplicate; old catalogs live until this session unregisters so
    /// a fork racing the next turn can still reproduce its own tool prefix.
    pub fn pin_tools(&self, session_id: &str, schema: &Value) -> Result<(Option<String>, Vec<String>), String> {
        let mut tools = Vec::new();
        let mut names = Vec::new();
        for tool in schema["tools"].as_array().into_iter().flatten() {
            let Some(name) = tool["name"].as_str().filter(|n| harness_tools::mcp::is_mcp_tool_name(n)) else {
                continue;
            };
            names.push(name.to_owned());
            tools.push(json!({
                "name": name,
                "description": tool["description"],
                "inputSchema": tool["parameters"],
            }));
        }
        if tools.is_empty() {
            return Ok((None, names));
        }
        let id = blake3::hash(&serde_json::to_vec(&tools).expect("serialize MCP catalog"))
            .to_hex().to_string();
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        let reg = sessions
            .get(session_id)
            .ok_or_else(|| format!("MCP session not registered: {session_id}"))?;
        reg.catalogs.lock().expect("mcp catalogs").entry(id.clone()).or_insert_with(|| tools.into());
        Ok((Some(id), names))
    }

    #[cfg(test)]
    pub(crate) fn record_completed_for_test(&self, sid: &str, id: CallId, name: String, result: ToolExecResult) {
        self.inner.sessions.lock().unwrap().get(sid).unwrap().completed.lock().unwrap().push((id,name,result));
    }

    pub fn take_completed(&self, session_id: &str) -> Vec<(CallId, String, ToolExecResult)> {
        self.inner.sessions.lock().expect("mcp_sessions").get(session_id)
            .map(|r| std::mem::take(&mut *r.completed.lock().expect("completed tools")))
            .unwrap_or_default()
    }

    /// 更新当前活跃回合的 `tool_cancel`（使 tools 在 Steer 宽限期内不提前被取消）。
    pub fn set_turn_cancel(&self, session_id: &str, cancel: CancellationToken) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session_id) {
            reg.completed = Default::default();
            *reg.turn_cancel.lock().expect("turn_cancel") = cancel;
        }
    }
}

#[derive(Deserialize)]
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
    let unauthorized = |output| (StatusCode::UNAUTHORIZED, Json(json!({"ok": false, "is_error": true, "output": output})));
    let token = headers
        .get("x-harness-mcp-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| unauthorized("MCP_UNAUTHORIZED: missing X-Harness-Mcp-Token"))?;
    let sid = inner.token_index.lock().expect("token_index").get(token).cloned()
        .ok_or_else(|| unauthorized("MCP_UNAUTHORIZED: invalid or expired session token"))?;
    let sessions = inner.sessions.lock().expect("mcp_sessions");
    sessions.get(&sid).filter(|r| r.token == token).cloned()
        .ok_or_else(|| unauthorized("MCP_UNAUTHORIZED: session closed"))
}

async fn handle_mcp_catalog(
    State(inner): State<Arc<AgyMcpInner>>,
    headers: HeaderMap,
) -> Result<Json<Value>, McpHttpReply> {
    let reg = authorized_session(&inner, &headers)?;
    let id = headers.get("x-harness-mcp-catalog").and_then(|v| v.to_str().ok());
    let catalogs = reg.catalogs.lock().expect("mcp catalogs");
    let tools = id.and_then(|id| catalogs.get(id)).ok_or_else(|| (
        StatusCode::NOT_FOUND,
        Json(json!({"output": "MCP_CATALOG_NOT_FOUND"})),
    ))?;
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

    let external_tool = !reg.readonly && harness_tools::mcp::is_mcp_tool_name(&req.tool)
        && reg.tool_runner.mcp_tools_schema().iter().any(|tool| tool["name"] == req.tool);
    if !(ALLOWED_MCP_TOOLS.contains(&req.tool.as_str()) || external_tool)
        || (req.tool == "browser" && !reg.browser_enabled)
        || (req.tool == "session_logs" && !reg.allow_session_logs)
        || (reg.readonly && !matches!(req.tool.as_str(), "read" | "grep" | "glob" | "session_logs"))
        || (reg.disable_subagent && req.tool == "subagent")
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

    let seq = inner.call_seq.fetch_add(1, Ordering::Relaxed);
    // JSON-RPC ids (often "2") are local to each short-lived MCP process, not persistent call identities.
    let nonce = match auth::random_secret() {
        Ok(nonce) => nonce,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,"is_error":true,"output":"Could not allocate unique tool call identity"}))),
    };
    let call_id = CallId::new(format!("mcp_{nonce}_{}", req.call_id.unwrap_or_else(|| seq.to_string())));
    let args = if req.arguments.is_null() {
        json!({})
    } else {
        req.arguments
    };
    let cancel = reg.turn_cancel.lock().expect("turn_cancel").clone();
    let exec_res = reg
        .tool_runner
        .execute(call_id.clone(), req.tool.clone(), args, cancel)
        .await;
    let content=match crate::runtime_bridge::tool_images::mcp_content(reg.image_store.as_ref(),&exec_res,reg.vision){Ok(content)=>content,Err(error)=>vec![json!({"type":"text","text":format!("TOOL_IMAGE_DELIVERY_FAILED: {error}")})]};
    reg.completed.lock().expect("completed tools").push((call_id, req.tool, exec_res.clone()));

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

#[cfg(test)]
mod tests {
    use super::*;
    use harness_runtime::actor::{BoxFuture, ToolExecResult};

    struct EchoToolRunner;

    impl ToolRunner for EchoToolRunner {
        fn execute(
            &self,
            call_id: CallId,
            name: String,
            input: Value,
            _cancel: CancellationToken,
        ) -> BoxFuture<ToolExecResult> {
            Box::pin(async move {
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
                }
            })
        }
    }

    async fn raw_post(addr: &str, token: &str, body_json: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_json}",
            body_json.len()
        );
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
    async fn loopback_rejects_bad_token_and_forwards_allowed_tool() {
        let srv = AgyMcpServer::new();
        let tok = srv.register_session("s1", PathBuf::from("."), Arc::new(EchoToolRunner));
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
        let (_, a)=raw_post(addr,&tok,r#"{"tool":"read","call_id":"2","arguments":{"path":"a"}}"#).await;
        let (_, b)=raw_post(addr,&tok,r#"{"tool":"read","call_id":"2","arguments":{"path":"b"}}"#).await;
        let parse=|s:&str| {let v:Value=serde_json::from_str(s.trim()).unwrap();serde_json::from_str::<Value>(v["output"].as_str().unwrap()).unwrap()["call_id"].clone()};
        assert_ne!(parse(&a),parse(&b),"MCP-local request ids must not merge persistent cards across turns");
    }
}
