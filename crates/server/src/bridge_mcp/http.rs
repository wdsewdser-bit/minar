//! The HTTP side: a listener on the loopback address, and the requests of the bridges.

use super::*;

// Fetch's bad-port table (https://fetch.spec.whatwg.org/#port-blocking).
// On systems with a low dynamic port range, port 0 can allocate one of these.
pub(super) const FETCH_BAD_PORTS: &[u16] = &[
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101, 102, 103, 104, 109,
    110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427, 465, 512, 513, 514, 515, 526, 530, 531,
    532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060,
    5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
];

pub(super) fn bind_fetch_listener<L>(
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

impl BridgeMcpServer {
    /// Starts the loopback server on `127.0.0.1:0` if it does not run yet, and returns the full URL, such as
    /// `http://127.0.0.1:54321/mcp/tool`.
    pub fn ensure_started(&self) -> Result<String, String> {
        self.start_at(None)
    }

    pub(super) fn start_at(&self, pinned_port: Option<u16>) -> Result<String, String> {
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
            .map_err(|_| "tokio runtime not active for BridgeMcpServer".to_owned())?;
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

    #[cfg(test)]
    pub(crate) async fn input_waiting(&self, token: &str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        handle_input_boundary(State(self.inner.clone()), headers).await.unwrap().0["waiting"] == true
    }
}

pub(super) fn authorized_session(
    inner: &BridgeMcpInner,
    headers: &HeaderMap,
) -> Result<SessionMcpRegistration, McpHttpReply> {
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

pub(super) async fn handle_input_boundary(
    State(inner): State<Arc<BridgeMcpInner>>,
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
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), actor.drop_known_notices()).await;
        }
    }
    let state = control.map(|control| control.state());
    Ok(Json(json!({"waiting":state.is_some_and(|state| state.waiting && !state.hard_stopped)})))
}

pub(super) async fn handle_mcp_catalog(
    State(inner): State<Arc<BridgeMcpInner>>,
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

pub(super) async fn handle_mcp_tool(
    State(inner): State<Arc<BridgeMcpInner>>,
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
