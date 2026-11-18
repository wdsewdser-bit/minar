//! 通用 MCP (Model Context Protocol) 客户端宿主（stdio 传输）。
//! Generic MCP client host over stdio JSON-RPC 2.0 using windowless \`harness-process\` spawning.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine as _;
use harness_store::Store;
use harness_types::ToolImage;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

use crate::jobs::CancelToken;

use crate::windows_process::{
    spawn_tree_with_hooks, terminate_process_tree_toolhelp, JobObject, ProcessControlHooks,
    SpawnTreeOutcome, DEFAULT_CLEANUP_TIMEOUT,
};

pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const DEFAULT_MCP_TIMEOUT_SECS: u64 = 120;
const MAX_MCP_TIMEOUT_SECS: u64 = 3600;
const MAX_STDERR_LINES: usize = 64;
const MAX_TOOLS_LIST_PAGES: usize = 32;

fn default_mcp_timeout_secs() -> u64 {
    DEFAULT_MCP_TIMEOUT_SECS
}

/// 单个 MCP 服务器配置（stdio）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub enabled: bool,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 客户端请求超时时间（秒），默认 120s（按 HARNESS-INTEGRATION.md）。
    #[serde(default = "default_mcp_timeout_secs")]
    pub timeout_secs: u64,
    /// 可选工具白名单；为空表示暴露服务器返回的全部工具（排除 blocked_tools）。
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// 显式屏蔽的工具名列表（例如 seat_stop、host_real_input）。
    #[serde(default)]
    pub blocked_tools: Vec<String>,
}

/// 全局 MCP 宿主配置，按服务器名有序存储。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl McpConfig {
    /// 按 HARNESS-INTEGRATION.md 预置 Anode MCP 默认示例（默认不启用）。
    pub fn default_with_anode_example() -> Self {
        let mut servers = BTreeMap::new();
        servers.insert(
            "anode".to_owned(),
            McpServerConfig {
                enabled: false,
                command: "D:/Computer Use/Anode/dist/anode.exe".to_owned(),
                args: vec!["mcp".to_owned()],
                env: BTreeMap::new(),
                cwd: None,
                timeout_secs: DEFAULT_MCP_TIMEOUT_SECS,
                allowed_tools: vec![
                    "anode_guide".into(),
                    "seat_status".into(),
                    "seat_lease".into(),
                    "seat_capabilities".into(),
                    "seat_run".into(),
                    "seat_windows".into(),
                    "seat_observe".into(),
                    "seat_element".into(),
                    "seat_wait".into(),
                    "seat_screenshot".into(),
                    "seat_click".into(),
                    "seat_type".into(),
                    "seat_key".into(),
                    "seat_exec".into(),
                    "seat_job".into(),
                ],
                blocked_tools: vec!["seat_stop".into(), "host_real_input".into()],
            },
        );
        Self { servers }
    }
}

pub fn validate_mcp_server_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("MCP server name must not be empty".to_owned());
    }
    if name.contains("__") {
        return Err(format!("MCP server name '{name}' must not contain '__'"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "MCP server name '{name}' may only contain ASCII letters, digits, '_' or '-'"
        ));
    }
    Ok(())
}

pub fn validate_mcp_config(cfg: &McpConfig) -> Result<(), String> {
    for (name, srv) in &cfg.servers {
        validate_mcp_server_name(name)?;
        if srv.enabled && srv.command.trim().is_empty() {
            return Err(format!("enabled MCP server '{name}' must specify a command"));
        }
        if srv.timeout_secs == 0 || srv.timeout_secs > MAX_MCP_TIMEOUT_SECS {
            return Err(format!(
                "MCP server '{name}' timeout_secs must be between 1 and {MAX_MCP_TIMEOUT_SECS}"
            ));
        }
    }
    Ok(())
}

pub fn qualify_mcp_tool_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

pub fn parse_mcp_tool_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

pub fn is_mcp_tool_name(name: &str) -> bool {
    !name.starts_with("mcp__harness__") && parse_mcp_tool_name(name).is_some()
}

/// 对工具定义列表按 (server, tool) 稳定排序，确保前缀序列化逐字节一致。
pub fn sort_mcp_tool_values(tools: &mut [Value]) {
    tools.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        let ak = parse_mcp_tool_name(an).unwrap_or(("", an));
        let bk = parse_mcp_tool_name(bn).unwrap_or(("", bn));
        ak.cmp(&bk).then_with(|| an.cmp(bn))
    });
}

fn normalize_input_schema(schema: &Value) -> Value {
    let mut map = match schema.as_object() {
        Some(obj) => obj.clone(),
        None => serde_json::Map::new(),
    };
    if !map.contains_key("type") {
        map.insert("type".to_owned(), json!("object"));
    }
    if map.get("type").and_then(Value::as_str) == Some("object") && !map.contains_key("properties") {
        map.insert("properties".to_owned(), json!({}));
    }
    Value::Object(map)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub server: String,
    pub name: String,
    pub qualified_name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
}

impl McpToolInfo {
    pub fn to_tool_schema_value(&self) -> Value {
        json!({
            "name": self.qualified_name,
            "description": self.description,
            "parameters": normalize_input_schema(&self.input_schema),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    Disabled,
    Connected,
    Disconnected,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerRuntimeStatus {
    pub name: String,
    pub enabled: bool,
    pub state: McpConnectionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tool_count: usize,
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct McpCallOutput {
    pub output: String,
    pub is_error: bool,
    pub images: Vec<ToolImage>,
}

#[derive(Clone, Debug)]
struct McpRpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl McpRpcError {
    fn format(&self) -> String {
        match &self.data {
            Some(data) if !data.is_null() => {
                format!("MCP RPC error {}: {} ({data})", self.code, self.message)
            }
            _ => format!("MCP RPC error {}: {}", self.code, self.message),
        }
    }
}

struct LiveStdioConnection {
    config: McpServerConfig,
    pid: u32,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    disconnect_reason: Arc<Mutex<Option<String>>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpRpcError>>>>>,
    stdin_tx: Mutex<Option<mpsc::SyncSender<String>>>,
    child: Mutex<Option<Child>>,
    job: Mutex<Option<Arc<JobObject>>>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    tools: Vec<McpToolInfo>,
    instructions: Option<String>,
}

impl LiveStdioConnection {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn recent_stderr(&self) -> String {
        let lines = self.stderr_lines.lock().expect("stderr_lines");
        if lines.is_empty() {
            String::new()
        } else {
            lines.iter().cloned().collect::<Vec<_>>().join(" | ")
        }
    }

    fn send_notification(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.write_json_line(&msg)
    }

    fn send_request_rx(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, McpRpcError>>), String> {
        if !self.is_alive() {
            let reason = self
                .disconnect_reason
                .lock()
                .expect("disconnect_reason")
                .clone()
                .unwrap_or_else(|| "connection closed".to_owned());
            return Err(format!("MCP server disconnected: {reason}"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().expect("pending");
            if !self.is_alive() {
                return Err("MCP server disconnected".to_owned());
            }
            pending.insert(id, tx);
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json_line(&payload) {
            self.pending.lock().expect("pending").remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    fn call_blocking(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (id, mut rx) = self.send_request_rx(method, params)?;
        let deadline = Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(rpc_err)) => return Err(rpc_err.format()),
                Err(oneshot::error::TryRecvError::Closed) => {
                    let stderr = self.recent_stderr();
                    let detail = if stderr.is_empty() {
                        "channel closed".to_owned()
                    } else {
                        format!("channel closed; stderr: {stderr}")
                    };
                    return Err(format!("MCP request '{method}' failed: {detail}"));
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        self.pending.lock().expect("pending").remove(&id);
                        return Err(format!(
                            "MCP request '{method}' timed out after {}s",
                            timeout.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn write_json_line(&self, value: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(value)
            .map_err(|e| format!("failed to serialize MCP JSON-RPC message: {e}"))?;
        line.push('\n');
        let tx_guard = self.stdin_tx.lock().expect("stdin_tx");
        let Some(tx) = tx_guard.as_ref() else {
            return Err("MCP stdin writer closed".to_owned());
        };
        tx.send(line)
            .map_err(|_| "MCP stdin writer channel disconnected".to_owned())
    }

    fn teardown(&self) {
        self.alive.store(false, Ordering::Release);
        {
            let mut guard = self.stdin_tx.lock().expect("stdin_tx");
            *guard = None;
        }
        {
            let mut pending = self.pending.lock().expect("pending");
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(McpRpcError {
                    code: -32000,
                    message: "MCP server shut down".to_owned(),
                    data: None,
                }));
            }
        }
        let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
        if let Some(job) = self.job.lock().expect("job").take() {
            let _ = job.terminate(1);
            let _ = job.wait_until_empty_deadline(deadline);
        }
        if let Some(mut child) = self.child.lock().expect("child").take() {
            let _ = child.kill();
            let _ = bounded_wait(&mut child, deadline);
        } else if self.pid != 0 {
            let _ = terminate_process_tree_toolhelp(self.pid, 1, deadline);
        }
        let threads = std::mem::take(&mut *self.threads.lock().expect("threads"));
        for handle in threads {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveStdioConnection {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn bounded_wait(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(15)));
            }
            Err(_) => return None,
        }
    }
}

enum ServerSlot {
    Disabled,
    Connected(Arc<LiveStdioConnection>),
    Error(String),
}

#[derive(Clone, Default)]
pub struct McpCatalogSnapshot {
    pub tools: Vec<McpToolInfo>,
    pub by_qualified_name: HashMap<String, McpToolInfo>,
    pub tool_schema_values: Vec<Value>,
    pub catalog_fingerprint: String,
    pub instructions_entries: Vec<String>,
}

struct McpHostInner {
    config: Mutex<McpConfig>,
    slots: Mutex<BTreeMap<String, ServerSlot>>,
    snapshot: Mutex<McpCatalogSnapshot>,
    op_lock: Mutex<()>,
    shutting_down: AtomicBool,
}

/// 通用 MCP 客户端宿主：管理多个 stdio MCP 服务器、工具目录缓存、权限元信息及进程树生命周期。
#[derive(Clone)]
pub struct McpHost {
    inner: Arc<McpHostInner>,
}

impl Default for McpHost {
    fn default() -> Self {
        Self::new()
    }
}

impl McpHost {
    pub fn new() -> Self {
        let host = Self {
            inner: Arc::new(McpHostInner {
                config: Mutex::new(McpConfig::default()),
                slots: Mutex::new(BTreeMap::new()),
                snapshot: Mutex::new(McpCatalogSnapshot::default()),
                op_lock: Mutex::new(()),
                shutting_down: AtomicBool::new(false),
            }),
        };
        host.rebuild_snapshot();
        host
    }

    pub fn config(&self) -> McpConfig {
        self.inner.config.lock().expect("mcp_config").clone()
    }

    pub fn snapshot(&self) -> McpCatalogSnapshot {
        self.inner.snapshot.lock().expect("mcp_snapshot").clone()
    }

    pub fn tools_schema_values(&self) -> Vec<Value> {
        self.inner
            .snapshot
            .lock()
            .expect("mcp_snapshot")
            .tool_schema_values
            .clone()
    }

    pub fn skills_entries(&self) -> Vec<String> {
        self.inner
            .snapshot
            .lock()
            .expect("mcp_snapshot")
            .instructions_entries
            .clone()
    }

    pub fn tool_info(&self, qualified_name: &str) -> Option<McpToolInfo> {
        self.inner
            .snapshot
            .lock()
            .expect("mcp_snapshot")
            .by_qualified_name
            .get(qualified_name)
            .cloned()
    }

    /// 同步应用配置：断开已移除/禁用/变更的服务器，连接新增/变更的启用服务器并刷新工具表。
    pub fn apply_config_sync(&self, cfg: McpConfig) -> McpCatalogSnapshot {
        let _op = self.inner.op_lock.lock().expect("mcp_op");
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return self.snapshot();
        }
        let prev_slots = {
            let mut guard = self.inner.slots.lock().expect("mcp_slots");
            std::mem::take(&mut *guard)
        };
        let mut reusable: BTreeMap<String, Arc<LiveStdioConnection>> = BTreeMap::new();
        for (name, slot) in prev_slots {
            match slot {
                ServerSlot::Connected(conn) => {
                    let keep = cfg
                        .servers
                        .get(&name)
                        .is_some_and(|new_cfg| new_cfg.enabled && new_cfg == &conn.config && conn.is_alive());
                    if keep {
                        reusable.insert(name, conn);
                    } else {
                        conn.teardown();
                    }
                }
                ServerSlot::Disabled | ServerSlot::Error(_) => {}
            }
        }

        let mut next_slots = BTreeMap::new();
        for (name, srv_cfg) in &cfg.servers {
            if !srv_cfg.enabled {
                next_slots.insert(name.clone(), ServerSlot::Disabled);
                continue;
            }
            if let Some(conn) = reusable.remove(name) {
                next_slots.insert(name.clone(), ServerSlot::Connected(conn));
                continue;
            }
            match connect_stdio_server(name, srv_cfg) {
                Ok(conn) => {
                    next_slots.insert(name.clone(), ServerSlot::Connected(Arc::new(conn)));
                }
                Err(err) => {
                    eprintln!("[mcp-host] failed to connect MCP server '{name}': {err}");
                    next_slots.insert(name.clone(), ServerSlot::Error(err));
                }
            }
        }

        *self.inner.config.lock().expect("mcp_config") = cfg;
        *self.inner.slots.lock().expect("mcp_slots") = next_slots;
        self.rebuild_snapshot()
    }

    /// 重连指定或全部已启用的 MCP 服务器，并刷新工具表。
    pub fn reconnect_server_sync(&self, server: Option<&str>) -> Result<McpCatalogSnapshot, String> {
        let _op = self.inner.op_lock.lock().expect("mcp_op");
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err("MCP host is shutting down".to_owned());
        }
        let cfg = self.inner.config.lock().expect("mcp_config").clone();
        if let Some(target) = server {
            if !cfg.servers.contains_key(target) {
                return Err(format!("unknown MCP server: {target}"));
            }
        }

        let targets: Vec<String> = match server {
            Some(s) => vec![s.to_owned()],
            None => cfg.servers.keys().cloned().collect(),
        };

        for name in targets {
            let old = self.inner.slots.lock().expect("mcp_slots").remove(&name);
            if let Some(ServerSlot::Connected(conn)) = old {
                conn.teardown();
            }
            let Some(srv_cfg) = cfg.servers.get(&name) else {
                continue;
            };
            if !srv_cfg.enabled {
                self.inner
                    .slots
                    .lock()
                    .expect("mcp_slots")
                    .insert(name, ServerSlot::Disabled);
                continue;
            }
            let next = match connect_stdio_server(&name, srv_cfg) {
                Ok(conn) => ServerSlot::Connected(Arc::new(conn)),
                Err(err) => ServerSlot::Error(err),
            };
            self.inner
                .slots
                .lock()
                .expect("mcp_slots")
                .insert(name, next);
        }

        Ok(self.rebuild_snapshot())
    }

    fn rebuild_snapshot(&self) -> McpCatalogSnapshot {
        let mut tools = Vec::new();
        let mut by_qualified_name = HashMap::new();
        let mut instructions_entries = Vec::new();

        {
            let slots = self.inner.slots.lock().expect("mcp_slots");
            for (server, slot) in slots.iter() {
                if let ServerSlot::Connected(conn) = slot {
                    if conn.is_alive() {
                        tools.extend(conn.tools.iter().cloned());
                        if let Some(inst) = conn.instructions.as_deref() {
                            let clean = inst.replace("\r\n", "\n").trim().to_owned();
                            if !clean.is_empty() {
                                instructions_entries.push(format!("[MCP:{server}] {clean}"));
                            }
                        }
                    }
                }
            }
        }

        tools.sort_by(|a, b| {
            a.server
                .cmp(&b.server)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
        });
        for t in &tools {
            by_qualified_name.insert(t.qualified_name.clone(), t.clone());
        }
        let mut tool_schema_values: Vec<Value> =
            tools.iter().map(McpToolInfo::to_tool_schema_value).collect();
        sort_mcp_tool_values(&mut tool_schema_values);

        instructions_entries.sort();
        instructions_entries.dedup();

        let serialized = serde_json::to_vec(&tool_schema_values).unwrap_or_default();
        let catalog_fingerprint = blake3::hash(&serialized).to_hex().to_string();

        let snap = McpCatalogSnapshot {
            tools,
            by_qualified_name,
            tool_schema_values,
            catalog_fingerprint,
            instructions_entries,
        };
        *self.inner.snapshot.lock().expect("mcp_snapshot") = snap.clone();
        snap
    }

    pub fn statuses(&self) -> Vec<McpServerRuntimeStatus> {
        let cfg = self.inner.config.lock().expect("mcp_config").clone();
        let slots = self.inner.slots.lock().expect("mcp_slots");
        cfg.servers
            .iter()
            .map(|(name, srv)| match slots.get(name) {
                Some(ServerSlot::Connected(conn)) => {
                    if conn.is_alive() {
                        McpServerRuntimeStatus {
                            name: name.clone(),
                            enabled: srv.enabled,
                            state: McpConnectionState::Connected,
                            error: None,
                            tool_count: conn.tools.len(),
                            tools: conn.tools.iter().map(|t| t.qualified_name.clone()).collect(),
                            instructions: conn.instructions.clone(),
                            pid: Some(conn.pid),
                        }
                    } else {
                        let reason = conn
                            .disconnect_reason
                            .lock()
                            .expect("disconnect_reason")
                            .clone()
                            .unwrap_or_else(|| "process exited".to_owned());
                        McpServerRuntimeStatus {
                            name: name.clone(),
                            enabled: srv.enabled,
                            state: McpConnectionState::Disconnected,
                            error: Some(reason),
                            tool_count: conn.tools.len(),
                            tools: conn.tools.iter().map(|t| t.qualified_name.clone()).collect(),
                            instructions: conn.instructions.clone(),
                            pid: Some(conn.pid),
                        }
                    }
                }
                Some(ServerSlot::Error(err)) => McpServerRuntimeStatus {
                    name: name.clone(),
                    enabled: srv.enabled,
                    state: McpConnectionState::Error,
                    error: Some(err.clone()),
                    tool_count: 0,
                    tools: Vec::new(),
                    instructions: None,
                    pid: None,
                },
                Some(ServerSlot::Disabled) | None => McpServerRuntimeStatus {
                    name: name.clone(),
                    enabled: srv.enabled,
                    state: McpConnectionState::Disabled,
                    error: None,
                    tool_count: 0,
                    tools: Vec::new(),
                    instructions: None,
                    pid: None,
                },
            })
            .collect()
    }

    pub fn status_json(&self) -> Value {
        let snap = self.snapshot();
        json!({
            "servers": self.statuses(),
            "catalog_fingerprint": snap.catalog_fingerprint,
            "tools": snap.tools,
        })
    }

    /// 异步调用指定 MCP 服务器的工具；若调用前连接已意外断开则尝试重连一次，调用途中断开不重放。
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        store: Option<&Store>,
        cancel: CancelToken,
    ) -> Result<McpCallOutput, String> {
        if cancel.is_cancelled() {
            return Err("CANCELLED: MCP tool call cancelled".to_owned());
        }
        let mut conn = self.get_connected_or_reconnect(server).await?;
        if !conn.is_alive() {
            let host = self.clone();
            let srv = server.to_owned();
            tokio::task::spawn_blocking(move || host.reconnect_server_sync(Some(&srv)))
                .await
                .map_err(|e| format!("MCP reconnect task failed: {e}"))??;
            conn = self.get_connected_or_reconnect(server).await?;
        }

        let timeout = Duration::from_secs(conn.config.timeout_secs.max(1));
        let (id, rx) = conn.send_request_rx(
            "tools/call",
            json!({
                "name": tool,
                "arguments": arguments,
            }),
        )?;

        let notify = Arc::new(Notify::new());
        let notify_hook = Arc::clone(&notify);
        let hook_id = cancel.register_abort_hook(move || notify_hook.notify_one());
        struct HookGuard {
            cancel: CancelToken,
            hook_id: Option<u64>,
        }
        impl Drop for HookGuard {
            fn drop(&mut self) {
                if let Some(id) = self.hook_id.take() {
                    self.cancel.unregister_abort_hook(id);
                }
            }
        }
        let _guard = HookGuard { cancel: cancel.clone(), hook_id };

        let result_val = tokio::select! {
            _ = notify.notified() => {
                conn.pending.lock().expect("pending").remove(&id);
                let _ = conn.send_notification("notifications/cancelled", Some(json!({ "requestId": id, "reason": "cancelled" })));
                return Err("CANCELLED: MCP tool call cancelled".to_owned());
            }
            _ = tokio::time::sleep(timeout) => {
                conn.pending.lock().expect("pending").remove(&id);
                return Err(format!("MCP tool '{server}/{tool}' timed out after {}s", timeout.as_secs()));
            }
            res = rx => {
                match res {
                    Ok(Ok(v)) => v,
                    Ok(Err(rpc_err)) => return Err(rpc_err.format()),
                    Err(_) => {
                        let _ = self.rebuild_snapshot();
                        let stderr = conn.recent_stderr();
                        let suffix = if stderr.is_empty() { String::new() } else { format!(" (stderr: {stderr})") };
                        return Err(format!("MCP server '{server}' disconnected during tool call{suffix}"));
                    }
                }
            }
        };

        Ok(decode_mcp_call_result(server, tool, result_val, store))
    }

    async fn get_connected_or_reconnect(&self, server: &str) -> Result<Arc<LiveStdioConnection>, String> {
        let existing = {
            let slots = self.inner.slots.lock().expect("mcp_slots");
            match slots.get(server) {
                Some(ServerSlot::Connected(conn)) if conn.is_alive() => Ok(Some(Arc::clone(conn))),
                Some(ServerSlot::Connected(_)) | Some(ServerSlot::Error(_)) => Ok(None),
                Some(ServerSlot::Disabled) => Err(format!("MCP server '{server}' is disabled")),
                None => Err(format!("MCP server '{server}' is not configured")),
            }
        }?;
        if let Some(conn) = existing {
            return Ok(conn);
        }
        let host = self.clone();
        let srv = server.to_owned();
        tokio::task::spawn_blocking(move || host.reconnect_server_sync(Some(&srv)))
            .await
            .map_err(|e| format!("MCP reconnect task failed: {e}"))??;
        let slots = self.inner.slots.lock().expect("mcp_slots");
        match slots.get(server) {
            Some(ServerSlot::Connected(conn)) if conn.is_alive() => Ok(Arc::clone(conn)),
            Some(ServerSlot::Error(err)) => Err(format!("MCP server '{server}' unavailable: {err}")),
            Some(ServerSlot::Disabled) => Err(format!("MCP server '{server}' is disabled")),
            _ => Err(format!("MCP server '{server}' disconnected")),
        }
    }

    /// 服务关闭时结束所有 MCP 子进程并等待回收。
    pub fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        let _op = self.inner.op_lock.lock().expect("mcp_op");
        let slots = {
            let mut guard = self.inner.slots.lock().expect("mcp_slots");
            std::mem::take(&mut *guard)
        };
        for (_, slot) in slots {
            if let ServerSlot::Connected(conn) = slot {
                conn.teardown();
            }
        }
        self.rebuild_snapshot();
    }
}

impl Drop for McpHostInner {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        let slots = std::mem::take(&mut *self.slots.lock().expect("mcp_slots"));
        for (_, slot) in slots {
            if let ServerSlot::Connected(conn) = slot {
                conn.teardown();
            }
        }
    }
}

fn connect_stdio_server(server_name: &str, cfg: &McpServerConfig) -> Result<LiveStdioConnection, String> {
    let mut cmd = harness_process::command(cfg.command.trim());
    cmd.args(&cfg.args);
    cmd.envs(&cfg.env);
    if let Some(cwd) = cfg.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let outcome = spawn_tree_with_hooks(&mut cmd, &ProcessControlHooks::default())
        .map_err(|e| format!("failed to spawn '{}': {e}", cfg.command))?;

    let (mut child, job) = match outcome {
        SpawnTreeOutcome::InJob { child, job } => (child, Some(job)),
        SpawnTreeOutcome::DegradedToolHelp { child, warning } => {
            eprintln!("[mcp-host] {server_name}: {warning}");
            (child, None)
        }
    };

    let pid = child.id();
    let stdin = child.stdin.take().ok_or_else(|| "missing stdin pipe".to_owned())?;
    let stdout = child.stdout.take().ok_or_else(|| "missing stdout pipe".to_owned())?;
    let stderr = child.stderr.take().ok_or_else(|| "missing stderr pipe".to_owned())?;

    let alive = Arc::new(AtomicBool::new(true));
    let disconnect_reason = Arc::new(Mutex::new(None));
    let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpRpcError>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

    let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(256);

    let writer_tx = stdin_tx.clone();
    let writer_alive = Arc::clone(&alive);
    let writer_reason = Arc::clone(&disconnect_reason);
    let writer_thread = std::thread::Builder::new()
        .name(format!("mcp-stdin-{server_name}"))
        .spawn(move || {
            let mut stdin = stdin;
            while let Ok(line) = stdin_rx.recv() {
                if let Err(err) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
                    let mut reason = writer_reason.lock().expect("disconnect_reason");
                    if reason.is_none() {
                        *reason = Some(format!("stdin write failed: {err}"));
                    }
                    writer_alive.store(false, Ordering::Release);
                    break;
                }
            }
        })
        .map_err(|e| format!("failed to spawn stdin writer thread: {e}"))?;

    let stderr_buf = Arc::clone(&stderr_lines);
    let stderr_thread = std::thread::Builder::new()
        .name(format!("mcp-stderr-{server_name}"))
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&raw).trim().to_owned();
                        if !line.is_empty() {
                            let mut q = stderr_buf.lock().expect("stderr_lines");
                            if q.len() >= MAX_STDERR_LINES {
                                q.pop_front();
                            }
                            q.push_back(line);
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("failed to spawn stderr reader thread: {e}"))?;

    let stdout_alive = Arc::clone(&alive);
    let stdout_reason = Arc::clone(&disconnect_reason);
    let stdout_pending = Arc::clone(&pending);
    let stdout_thread = std::thread::Builder::new()
        .name(format!("mcp-stdout-{server_name}"))
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason = Some("stdout EOF".to_owned());
                        }
                        break;
                    }
                    Err(err) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason = Some(format!("stdout read error: {err}"));
                        }
                        break;
                    }
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&raw);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                            if msg.get("method").is_some() {
                                let resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": "Method not found" }
                                });
                                if let Ok(mut s) = serde_json::to_string(&resp) {
                                    s.push('\n');
                                    let _ = writer_tx.try_send(s);
                                }
                                continue;
                            }
                            let waiter = stdout_pending.lock().expect("pending").remove(&id);
                            if let Some(tx) = waiter {
                                if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                                    let err = McpRpcError {
                                        code: err_obj.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                                        message: err_obj
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("unknown MCP error")
                                            .to_owned(),
                                        data: err_obj.get("data").cloned(),
                                    };
                                    let _ = tx.send(Err(err));
                                } else {
                                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result));
                                }
                            }
                        }
                    }
                }
            }
            stdout_alive.store(false, Ordering::Release);
            let mut p = stdout_pending.lock().expect("pending");
            let reason = stdout_reason
                .lock()
                .expect("disconnect_reason")
                .clone()
                .unwrap_or_else(|| "MCP server disconnected".to_owned());
            for (_, tx) in p.drain() {
                let _ = tx.send(Err(McpRpcError {
                    code: -32000,
                    message: reason.clone(),
                    data: None,
                }));
            }
        })
        .map_err(|e| format!("failed to spawn stdout reader thread: {e}"))?;

    let mut conn = LiveStdioConnection {
        config: cfg.clone(),
        pid,
        next_id: AtomicU64::new(1),
        alive,
        disconnect_reason,
        pending,
        stdin_tx: Mutex::new(Some(stdin_tx)),
        child: Mutex::new(Some(child)),
        job: Mutex::new(job),
        stderr_lines,
        threads: Mutex::new(vec![writer_thread, stdout_thread, stderr_thread]),
        tools: Vec::new(),
        instructions: None,
    };

    let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
    let init_res = match conn.call_blocking(
        "initialize",
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "harness",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }),
        timeout,
    ) {
        Ok(v) => v,
        Err(e) => {
            conn.teardown();
            return Err(format!("MCP initialize failed: {e}"));
        }
    };

    conn.instructions = init_res
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Err(e) = conn.send_notification("notifications/initialized", None) {
        conn.teardown();
        return Err(format!("MCP notifications/initialized failed: {e}"));
    }

    let allow_set: BTreeSet<&str> = cfg.allowed_tools.iter().map(String::as_str).collect();
    let block_set: BTreeSet<&str> = cfg.blocked_tools.iter().map(String::as_str).collect();

    let mut discovered = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_TOOLS_LIST_PAGES {
        let params = match cursor.as_deref() {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = match conn.call_blocking("tools/list", params, timeout) {
            Ok(v) => v,
            Err(e) => {
                conn.teardown();
                return Err(format!("MCP tools/list failed: {e}"));
            }
        };
        if let Some(arr) = page.get("tools").and_then(Value::as_array) {
            for item in arr {
                let Some(raw_name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if block_set.contains(raw_name) {
                    continue;
                }
                if !allow_set.is_empty() && !allow_set.contains(raw_name) {
                    continue;
                }
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let input_schema = item
                    .get("inputSchema")
                    .or_else(|| item.get("parameters"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                let annotations = item.get("annotations");
                let read_only_hint = annotations
                    .and_then(|a| a.get("readOnlyHint"))
                    .and_then(Value::as_bool);
                let destructive_hint = annotations
                    .and_then(|a| a.get("destructiveHint"))
                    .and_then(Value::as_bool);
                discovered.push(McpToolInfo {
                    server: server_name.to_owned(),
                    name: raw_name.to_owned(),
                    qualified_name: qualify_mcp_tool_name(server_name, raw_name),
                    description,
                    input_schema: normalize_input_schema(&input_schema),
                    read_only_hint,
                    destructive_hint,
                });
            }
        }
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }

    discovered.sort_by(|a, b| a.name.cmp(&b.name));
    discovered.dedup_by(|a, b| a.name == b.name);
    conn.tools = discovered;
    Ok(conn)
}

fn decode_mcp_call_result(
    server: &str,
    tool: &str,
    result: Value,
    store: Option<&Store>,
) -> McpCallOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let structured = result
        .get("structuredContent")
        .filter(|v| !v.is_null())
        .cloned();
    let structured_dims = structured.as_ref().and_then(|s| {
        let w = s.get("width").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok())?;
        let h = s.get("height").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok())?;
        Some((w, h))
    });

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for (idx, item) in items.iter().enumerate() {
            match item.get("type").and_then(Value::as_str).unwrap_or("text") {
                "text" => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            text_parts.push(t.to_owned());
                        }
                    }
                }
                "image" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    let b64 = item.get("data").and_then(Value::as_str).unwrap_or("");
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                        let (width, height) = structured_dims
                            .or_else(|| probe_image_dimensions(&bytes))
                            .unwrap_or((0, 0));
                        if let Some(st) = store {
                            if let Ok(blob) = st.put_blob(&bytes, mime) {
                                let ext = match mime {
                                    "image/jpeg" | "image/jpg" => "jpg",
                                    "image/webp" => "webp",
                                    _ => "png",
                                };
                                images.push(ToolImage {
                                    blob,
                                    path: format!("mcp://{server}/{tool}/{idx}.{ext}"),
                                    width,
                                    height,
                                });
                            }
                        }
                    } else {
                        text_parts.push(format!("[invalid base64 image: {mime}]"));
                    }
                }
                "audio" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("audio/wav");
                    let approx_bytes = item
                        .get("data")
                        .and_then(Value::as_str)
                        .map(|s| s.len() * 3 / 4)
                        .unwrap_or(0);
                    text_parts.push(format!("[audio omitted: {mime}, ~{approx_bytes} bytes]"));
                }
                _ => {
                    if let Ok(s) = serde_json::to_string(item) {
                        text_parts.push(s);
                    }
                }
            }
        }
    }

    if let Some(sc) = structured {
        if let Ok(sc_json) = serde_json::to_string(&sc) {
            if text_parts.is_empty() {
                text_parts.push(sc_json);
            } else {
                text_parts.push(format!("[structuredContent] {sc_json}"));
            }
        }
    }

    if text_parts.is_empty() && !images.is_empty() {
        text_parts.push(format!("received {} image(s) from {server}/{tool}", images.len()));
    }

    let output = if text_parts.is_empty() {
        serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_owned())
    } else {
        text_parts.join("\n")
    };

    McpCallOutput {
        output,
        is_error,
        images,
    }
}

fn probe_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w, h));
    }
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xFF {
                break;
            }
            let marker = bytes[i + 1];
            i += 2;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if len < 2 || i + len > bytes.len() {
                break;
            }
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) && len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return Some((w, h));
            }
            i += len;
        }
    }
    None
}
