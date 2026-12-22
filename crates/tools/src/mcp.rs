//! 通用 MCP (Model Context Protocol) 客户端宿主（stdio 传输）。
//! Generic MCP client host over stdio JSON-RPC 2.0 using windowless \`harness-process\` spawning.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Stdio};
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
    spawn_tree_with_hooks, JobObject, ProcessControlHooks,
    SpawnTreeOutcome, DEFAULT_CLEANUP_TIMEOUT,
};

pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const DEFAULT_MCP_TIMEOUT_SECS: u64 = 120;
const MAX_MCP_TIMEOUT_SECS: u64 = 3600;
const MAX_STDERR_LINES: usize = 64;
const MAX_TOOLS_LIST_PAGES: usize = 32;
pub(crate) const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const TEARDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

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

impl McpServerConfig {
    /// 屏蔽名单优先；白名单为空表示不限制。列出工具和调用工具都按这一条判断。
    fn allows_tool(&self, tool: &str) -> bool {
        let named = |list: &[String]| list.iter().any(|name| name == tool);
        !named(&self.blocked_tools) && (self.allowed_tools.is_empty() || named(&self.allowed_tools))
    }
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
                command: String::new(),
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

/// Old Anode events used a single separator. Do not guess a server for other legacy names.
pub fn restore_legacy_anode_tool_name(name: &str) -> String {
    if parse_mcp_tool_name(name).is_none() {
        if let Some(tool) = name.strip_prefix("mcp__anode_").filter(|tool| !tool.is_empty()) {
            return qualify_mcp_tool_name("anode", tool);
        }
    }
    name.to_owned()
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
    Connecting,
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

enum PendingReply {
    Async(oneshot::Sender<Result<Value, McpRpcError>>),
    Sync(mpsc::SyncSender<Result<Value, McpRpcError>>),
}

impl PendingReply {
    fn send(self, value: Result<Value, McpRpcError>) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(value);
            }
            Self::Sync(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

struct CancelHookGuard {
    cancel: CancelToken,
    hook_id: Option<u64>,
}

impl Drop for CancelHookGuard {
    fn drop(&mut self) {
        if let Some(id) = self.hook_id.take() {
            self.cancel.unregister_abort_hook(id);
        }
    }
}

struct LiveStdioConnection {
    config: McpServerConfig,
    pid: u32,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    torn_down: AtomicBool,
    disconnect_reason: Arc<Mutex<Option<String>>>,
    pending: Arc<Mutex<HashMap<u64, PendingReply>>>,
    stdin_tx: Arc<Mutex<Option<tokio::sync::mpsc::Sender<String>>>>,
    child: Mutex<Option<Child>>,
    job: Mutex<Option<Arc<JobObject>>>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    threads: Mutex<Vec<(JoinHandle<()>, mpsc::Receiver<()>)>>,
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

    fn serialize_line(value: &Value) -> Result<String, String> {
        let mut line = serde_json::to_string(value)
            .map_err(|e| format!("failed to serialize MCP JSON-RPC message: {e}"))?;
        line.push('\n');
        Ok(line)
    }

    fn clone_stdin_tx(&self) -> Result<tokio::sync::mpsc::Sender<String>, String> {
        let tx_guard = self.stdin_tx.lock().expect("stdin_tx");
        tx_guard
            .as_ref()
            .cloned()
            .ok_or_else(|| "MCP stdin writer closed".to_owned())
    }

    fn try_send_notification(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        let line = Self::serialize_line(&msg)?;
        let tx = self.clone_stdin_tx()?;
        match tx.try_send(line) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                Err("MCP stdin writer queue is full".to_owned())
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err("MCP stdin writer channel disconnected".to_owned())
            }
        }
    }

    fn send_notification_blocking(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.write_json_line_blocking(&msg, timeout, cancelled)
    }

    async fn send_request_rx_async(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancelToken,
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
            pending.insert(id, PendingReply::Async(tx));
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json_line_async(&payload, timeout, cancel).await {
            self.pending.lock().expect("pending").remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    fn send_request_rx_blocking(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(u64, mpsc::Receiver<Result<Value, McpRpcError>>), String> {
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
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut pending = self.pending.lock().expect("pending");
            if !self.is_alive() {
                return Err("MCP server disconnected".to_owned());
            }
            pending.insert(id, PendingReply::Sync(tx));
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json_line_blocking(&payload, timeout, cancelled) {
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
        cancelled: &impl Fn() -> bool,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        let (id, rx) = self.send_request_rx_blocking(method, params, timeout, cancelled)?;
        loop {
            if cancelled() {
                self.pending.lock().expect("pending").remove(&id);
                return Err("MCP probe cancelled".to_owned());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.pending.lock().expect("pending").remove(&id);
                return Err(format!(
                    "MCP request '{method}' timed out after {}s",
                    timeout.as_secs()
                ));
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(rpc_err)) => return Err(rpc_err.format()),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let stderr = self.recent_stderr();
                    let detail = if stderr.is_empty() {
                        "channel closed".to_owned()
                    } else {
                        format!("channel closed; stderr: {stderr}")
                    };
                    return Err(format!("MCP request '{method}' failed: {detail}"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    async fn write_json_line_async(
        &self,
        value: &Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        let line = Self::serialize_line(value)?;
        let tx = self.clone_stdin_tx()?;
        match tx.try_send(line) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err("MCP stdin writer channel disconnected".to_owned())
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(line)) => {
                if cancel.is_cancelled() {
                    return Err("CANCELLED: MCP tool call cancelled".to_owned());
                }
                let notify = Arc::new(Notify::new());
                let notify_hook = Arc::clone(&notify);
                let hook_id = cancel.register_abort_hook(move || notify_hook.notify_one());
                let _guard = CancelHookGuard {
                    cancel: cancel.clone(),
                    hook_id,
                };
                tokio::select! {
                    _ = async {
                        let notified = notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if cancel.is_cancelled() { return; }
                        notified.await;
                    } => Err("CANCELLED: MCP tool call cancelled".to_owned()),
                    _ = tokio::time::sleep(timeout) => {
                        Err("MCP stdin writer timed out (backpressure)".to_owned())
                    }
                    res = tx.send(line) => {
                        res.map_err(|_| "MCP stdin writer channel disconnected".to_owned())
                    }
                }
            }
        }
    }

    fn write_json_line_blocking(
        &self,
        value: &Value,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut line = Self::serialize_line(value)?;
        let tx = self.clone_stdin_tx()?;
        let deadline = Instant::now() + timeout;
        loop {
            match tx.try_send(line) {
                Ok(()) => return Ok(()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return Err("MCP stdin writer channel disconnected".to_owned());
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                    line = returned;
                    if cancelled() {
                        return Err("MCP probe cancelled".to_owned());
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err("MCP stdin writer timed out (backpressure)".to_owned());
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(5)));
                }
            }
        }
    }

    fn teardown(&self) {
        // 显式 teardown 之后 Drop 还会再调一次；第二次必须是空操作，否则会按已回收的 PID 杀进程树。
        // Drop runs teardown again after an explicit call; the repeat must be a no-op.
        if self.torn_down.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(test)]
        tests::TEARDOWN_RUNS.with(|c| c.set(c.get() + 1));
        self.alive.store(false, Ordering::Release);
        {
            let mut guard = self.stdin_tx.lock().expect("stdin_tx");
            *guard = None;
        }
        {
            let mut pending = self.pending.lock().expect("pending");
            for (_, tx) in pending.drain() {
                tx.send(Err(McpRpcError {
                    code: -32000,
                    message: "MCP server shut down".to_owned(),
                    data: None,
                }));
            }
        }
        let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
        let job = self.job.lock().expect("job").take();
        let mut child = self.child.lock().expect("child").take();
        // Without a Job the tree walk must run while the child handle still pins the PID.
        if job.is_some() || child.is_some() {
            crate::process_guard::terminate_tree(job.as_deref(), self.pid, 1, deadline);
        }
        if let Some(child) = child.as_mut() {
            crate::process_guard::kill_child_bounded(child, deadline);
        }
        let threads = std::mem::take(&mut *self.threads.lock().expect("threads"));
        let join_deadline = Instant::now() + TEARDOWN_JOIN_TIMEOUT;
        for (handle, done_rx) in threads {
            let _ = join_thread_bounded(handle, done_rx, join_deadline);
        }
    }
}

fn join_thread_bounded(
    handle: JoinHandle<()>,
    done_rx: mpsc::Receiver<()>,
    deadline: Instant,
) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match done_rx.recv_timeout(remaining) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            true
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Detach stuck reader/writer thread rather than hanging teardown forever.
            drop(handle);
            false
        }
    }
}

impl Drop for LiveStdioConnection {
    fn drop(&mut self) {
        self.teardown();
    }
}

enum ServerSlot {
    Disabled,
    Connecting(u64),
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

type McpProbe = (String, McpServerConfig, u64);

enum PublishMode<'a> {
    ReplaceConfig(McpConfig),
    ForceReconnect(Option<&'a str>),
    ReconnectIfDead(&'a str),
}

struct McpHostInner {
    config: Mutex<McpConfig>,
    slots: Mutex<BTreeMap<String, ServerSlot>>,
    snapshot: Mutex<McpCatalogSnapshot>,
    op_lock: std::sync::RwLock<()>,
    updates: Mutex<()>,
    probe_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    reconnect_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    slot_notify: Arc<Notify>,
    next_probe: AtomicU64,
    retired: Mutex<Vec<Arc<LiveStdioConnection>>>,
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
                op_lock: std::sync::RwLock::new(()),
                updates: Mutex::new(()),
                probe_locks: Mutex::new(HashMap::new()),
                reconnect_locks: Mutex::new(HashMap::new()),
                slot_notify: Arc::new(Notify::new()),
                next_probe: AtomicU64::new(1),
                retired: Mutex::new(Vec::new()),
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

    fn server_probe_lock(&self, name: &str) -> Arc<Mutex<()>> {
        let mut locks = self.inner.probe_locks.lock().expect("mcp probe_locks");
        Arc::clone(
            locks
                .entry(name.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn server_reconnect_lock(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.inner.reconnect_locks.lock().expect("mcp reconnect_locks");
        Arc::clone(
            locks
                .entry(name.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Publish desired configuration before starting any stdio work.
    pub fn apply_config_background(&self, cfg: McpConfig) {
        self.spawn_probes(
            self.publish_config(PublishMode::ReplaceConfig(cfg))
                .unwrap_or_default(),
        );
    }

    pub fn reconnect_server_background(&self, server: Option<&str>) -> Result<(), String> {
        self.spawn_probes(self.publish_config(PublishMode::ForceReconnect(server))?);
        Ok(())
    }

    pub fn apply_config_sync(&self, cfg: McpConfig) -> McpCatalogSnapshot {
        self.probe(
            self.publish_config(PublishMode::ReplaceConfig(cfg))
                .unwrap_or_default(),
        );
        self.snapshot()
    }

    pub fn reconnect_server_sync(&self, server: Option<&str>) -> Result<McpCatalogSnapshot, String> {
        self.probe(self.publish_config(PublishMode::ForceReconnect(server))?);
        Ok(self.snapshot())
    }

    fn reconnect_if_dead_sync(&self, server: &str) -> Result<(), String> {
        let probes = self.publish_config(PublishMode::ReconnectIfDead(server))?;
        if !probes.is_empty() {
            self.probe(probes);
        }
        Ok(())
    }

    // Only this short critical section changes desired state. No child process I/O here.
    fn publish_config(&self, mode: PublishMode<'_>) -> Result<Vec<McpProbe>, String> {
        let _update = self.inner.updates.lock().expect("mcp updates");
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err("MCP host is shutting down".to_owned());
        }
        let mut current = self.inner.config.lock().expect("mcp_config");
        if let PublishMode::ReconnectIfDead(target) = mode {
            let Some(srv) = current.servers.get(target).cloned() else {
                return Err(format!("unknown MCP server: {target}"));
            };
            if !srv.enabled {
                return Err(format!("MCP server '{target}' is disabled"));
            }
            let mut slots = self.inner.slots.lock().expect("mcp_slots");
            match slots.get(target) {
                Some(ServerSlot::Connected(conn)) if conn.is_alive() => {
                    return Ok(Vec::new());
                }
                Some(ServerSlot::Connecting(_)) => {
                    return Ok(Vec::new());
                }
                _ => {}
            }
            let old = slots.remove(target);
            if let Some(ServerSlot::Connected(conn)) = old {
                self.inner
                    .retired
                    .lock()
                    .expect("mcp retired connections")
                    .push(conn);
            }
            let generation = self.inner.next_probe.fetch_add(1, Ordering::Relaxed);
            slots.insert(target.to_owned(), ServerSlot::Connecting(generation));
            drop(slots);
            drop(current);
            self.rebuild_snapshot();
            self.inner.slot_notify.notify_waiters();
            return Ok(vec![(target.to_owned(), srv, generation)]);
        }

        let (config, target) = match mode {
            PublishMode::ReplaceConfig(cfg) => (Some(cfg), None),
            PublishMode::ForceReconnect(target) => (None, target),
            PublishMode::ReconnectIfDead(_) => unreachable!(),
        };
        let force = config.is_none();
        let cfg = config.as_ref().unwrap_or(&current);
        if let Some(target) = target {
            if !cfg.servers.contains_key(target) {
                return Err(format!("unknown MCP server: {target}"));
            }
        }
        let mut slots = self.inner.slots.lock().expect("mcp_slots");
        let mut retired = self.inner.retired.lock().expect("mcp retired connections");
        let mut prev = std::mem::take(&mut *slots);
        let mut probes = Vec::new();
        for (name, srv) in &cfg.servers {
            let old = prev.remove(name);
            let forced = force && target.is_none_or(|target| target == name);
            let keep = !forced && (force || current.servers.get(name) == Some(srv))
                && match old.as_ref() {
                    Some(ServerSlot::Connected(conn)) => conn.is_alive() || force,
                    Some(ServerSlot::Connecting(_)) => true,
                    Some(ServerSlot::Error(_)) => force,
                    _ => false,
                };
            let slot = if !srv.enabled {
                prev.extend(old.map(|slot| (name.clone(), slot)));
                ServerSlot::Disabled
            } else if keep {
                old.expect("existing MCP slot")
            } else {
                prev.extend(old.map(|slot| (name.clone(), slot)));
                let generation = self.inner.next_probe.fetch_add(1, Ordering::Relaxed);
                probes.push((name.clone(), srv.clone(), generation));
                ServerSlot::Connecting(generation)
            };
            slots.insert(name.clone(), slot);
        }
        retired.extend(prev.into_values().filter_map(|slot| match slot {
            ServerSlot::Connected(conn) => Some(conn),
            _ => None,
        }));
        drop(retired);
        drop(slots);
        if let Some(cfg) = config {
            *current = cfg;
        }
        drop(current);
        self.rebuild_snapshot();
        self.inner.slot_notify.notify_waiters();
        Ok(probes)
    }

    fn spawn_probes(&self, probes: Vec<McpProbe>) {
        if probes.is_empty() && self.inner.retired.lock().expect("mcp retired connections").is_empty() {
            return;
        }
        let host = self.clone();
        std::thread::spawn(move || host.probe(probes));
    }

    fn probe_is_current(&self, name: &str, generation: u64) -> bool {
        !self.inner.shutting_down.load(Ordering::Acquire)
            && matches!(self.inner.slots.lock().expect("mcp_slots").get(name),
                Some(ServerSlot::Connecting(current)) if *current == generation)
    }

    fn teardown_retired(&self) {
        let retired = std::mem::take(&mut *self.inner.retired.lock().expect("mcp retired connections"));
        for conn in retired {
            conn.teardown();
        }
    }

    fn probe(&self, probes: Vec<McpProbe>) {
        let _op = self.inner.op_lock.read().expect("mcp_op");
        std::thread::scope(|scope| {
            scope.spawn(|| self.teardown_retired());
            for (name, cfg, generation) in probes {
                scope.spawn(move || self.probe_one(name, cfg, generation));
            }
        });
    }

    fn probe_one(&self, name: String, cfg: McpServerConfig, generation: u64) {
        let probe_lock = self.server_probe_lock(&name);
        let _probe_guard = probe_lock.lock().expect("mcp probe lock");
        let current = || self.probe_is_current(&name, generation);
        if !current() {
            return;
        }
        let result = connect_stdio_server(&name, &cfg, &|| !current());
        let _update = self.inner.updates.lock().expect("mcp updates");
        if !current() {
            // Dropping a connection can wait on its child process; do it outside the state lock.
            drop(_update);
            drop(result);
            self.inner.slot_notify.notify_waiters();
            return;
        }
        let slot = match result {
            Ok(conn) => ServerSlot::Connected(Arc::new(conn)),
            Err(err) => {
                eprintln!("[mcp-host] failed to connect MCP server '{name}': {err}");
                ServerSlot::Error(err)
            }
        };
        self.inner.slots.lock().expect("mcp_slots").insert(name, slot);
        self.rebuild_snapshot();
        self.inner.slot_notify.notify_waiters();
    }

    fn rebuild_snapshot(&self) -> McpCatalogSnapshot {
        let mut tools = Vec::new();
        let mut by_qualified_name = HashMap::new();
        let mut instructions_entries = Vec::new();

        let slots = self.inner.slots.lock().expect("mcp_slots");
        {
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
                Some(ServerSlot::Connecting(_)) | Some(ServerSlot::Disabled) | None => McpServerRuntimeStatus {
                    name: name.clone(),
                    enabled: srv.enabled,
                    state: if srv.enabled { McpConnectionState::Connecting } else { McpConnectionState::Disabled },
                    error: None,
                    tool_count: 0,
                    tools: Vec::new(),
                    instructions: None,
                    pid: None,
                },
            })
            .collect()
    }

    pub fn settings_json(&self) -> Value {
        let _update = self.inner.updates.lock().expect("mcp updates");
        json!({ "config": self.config(), "runtime": self.status_json() })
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
        let mut conn = self.connection_for_tool(server, tool, &cancel).await?;
        let mut timeout = Duration::from_secs(conn.config.timeout_secs.max(1));
        let (id, rx) = match conn
            .send_request_rx_async(
                "tools/call",
                json!({
                    "name": tool,
                    "arguments": arguments.clone(),
                }),
                timeout,
                &cancel,
            )
            .await
        {
            Ok(pair) => pair,
            Err(_) if !conn.is_alive() && !cancel.is_cancelled() => {
                // Connection died before the request could be dispatched; serialize one reconnect attempt.
                conn = self.connection_for_tool(server, tool, &cancel).await?;
                timeout = Duration::from_secs(conn.config.timeout_secs.max(1));
                conn.send_request_rx_async(
                    "tools/call",
                    json!({
                        "name": tool,
                        "arguments": arguments,
                    }),
                    timeout,
                    &cancel,
                )
                .await?
            }
            Err(err) => return Err(err),
        };

        let notify = Arc::new(Notify::new());
        let notify_hook = Arc::clone(&notify);
        let hook_id = cancel.register_abort_hook(move || notify_hook.notify_one());
        let _guard = CancelHookGuard { cancel: cancel.clone(), hook_id };

        let result_val = tokio::select! {
            _ = async {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if cancel.is_cancelled() { return; }
                notified.await;
            } => {
                conn.pending.lock().expect("pending").remove(&id);
                let _ = conn.try_send_notification("notifications/cancelled", Some(json!({ "requestId": id, "reason": "cancelled" })));
                return Err("CANCELLED: MCP tool call cancelled".to_owned());
            }
            _ = tokio::time::sleep(timeout) => {
                conn.pending.lock().expect("pending").remove(&id);
                let _ = conn.try_send_notification("notifications/cancelled", Some(json!({ "requestId": id, "reason": "timeout" })));
                return Err(format!("MCP tool '{server}/{tool}' timed out after {}s; outcome unknown, not retried", timeout.as_secs()));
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

    /// 没列出的工具仍可能被按名字点到，所以调用时再查一次名单；用连接自己的配置，重连后换了名单也算数。
    async fn connection_for_tool(
        &self,
        server: &str,
        tool: &str,
        cancel: &CancelToken,
    ) -> Result<Arc<LiveStdioConnection>, String> {
        let conn = self.get_connected_or_reconnect(server, cancel).await?;
        if !conn.config.allows_tool(tool) {
            return Err(format!(
                "PERMISSION_DENIED: MCP tool '{tool}' is not enabled in the settings of server '{server}'"
            ));
        }
        Ok(conn)
    }

    async fn get_connected_or_reconnect(
        &self,
        server: &str,
        cancel: &CancelToken,
    ) -> Result<Arc<LiveStdioConnection>, String> {
        let fast = {
            let slots = self.inner.slots.lock().expect("mcp_slots");
            match slots.get(server) {
                Some(ServerSlot::Connected(conn)) if conn.is_alive() => Ok(Some(Arc::clone(conn))),
                Some(ServerSlot::Connected(_))
                | Some(ServerSlot::Error(_))
                | Some(ServerSlot::Connecting(_)) => Ok(None),
                Some(ServerSlot::Disabled) => Err(format!("MCP server '{server}' is disabled")),
                None => Err(format!("MCP server '{server}' is not configured")),
            }
        }?;
        if let Some(conn) = fast {
            return Ok(conn);
        }

        let cancel_notify = Arc::new(Notify::new());
        let cancel_hook = Arc::clone(&cancel_notify);
        let hook_id = cancel.register_abort_hook(move || cancel_hook.notify_waiters());
        let _cancel_guard = CancelHookGuard {
            cancel: cancel.clone(),
            hook_id,
        };
        let wait_cancel = || {
            let notify = Arc::clone(&cancel_notify);
            let token = cancel.clone();
            async move {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if token.is_cancelled() {
                    return;
                }
                notified.await;
            }
        };

        // Serialize concurrent reconnects per server without blocking Tokio worker threads.
        let lock = self.server_reconnect_lock(server);
        let _reconnect_guard = tokio::select! {
            guard = lock.lock() => guard,
            _ = wait_cancel() => return Err("CANCELLED: MCP tool call cancelled".to_owned()),
        };

        let wait_timeout = {
            let cfg = self.inner.config.lock().expect("mcp_config");
            let secs = cfg
                .servers
                .get(server)
                .map(|s| s.timeout_secs.max(1))
                .unwrap_or(DEFAULT_MCP_TIMEOUT_SECS);
            Duration::from_secs(secs.saturating_add(5))
        };
        let wait_deadline = Instant::now() + wait_timeout;

        loop {
            let notified = self.inner.slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let state = {
                let slots = self.inner.slots.lock().expect("mcp_slots");
                match slots.get(server) {
                    Some(ServerSlot::Connected(conn)) if conn.is_alive() => {
                        return Ok(Arc::clone(conn));
                    }
                    Some(ServerSlot::Disabled) => {
                        return Err(format!("MCP server '{server}' is disabled"));
                    }
                    None => {
                        return Err(format!("MCP server '{server}' is not configured"));
                    }
                    Some(ServerSlot::Connecting(_)) => true,
                    Some(ServerSlot::Connected(_)) | Some(ServerSlot::Error(_)) => false,
                }
            };
            if !state {
                break;
            }
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return Err("MCP host is shutting down".to_owned());
            }
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("MCP server '{server}' connect timed out"));
            }
            tokio::select! {
                _ = notified => {}
                _ = wait_cancel() => return Err("CANCELLED: MCP tool call cancelled".to_owned()),
                _ = tokio::time::sleep(remaining) => {
                    return Err(format!("MCP server '{server}' connect timed out"));
                }
            }
        }

        let host = self.clone();
        let srv = server.to_owned();
        let reconnect_task =
            tokio::task::spawn_blocking(move || host.reconnect_if_dead_sync(&srv));
        tokio::select! {
            res = reconnect_task => {
                res.map_err(|e| format!("MCP reconnect task failed: {e}"))??;
            }
            _ = wait_cancel() => {
                return Err("CANCELLED: MCP tool call cancelled".to_owned());
            }
        }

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
        self.inner.slot_notify.notify_waiters();
        let _op = self.inner.op_lock.write().expect("mcp_op");
        let update = self.inner.updates.lock().expect("mcp updates");
        let slots = {
            let mut guard = self.inner.slots.lock().expect("mcp_slots");
            std::mem::take(&mut *guard)
        };
        self.rebuild_snapshot();
        drop(update);
        self.inner.slot_notify.notify_waiters();
        self.teardown_retired();
        for (_, slot) in slots {
            if let ServerSlot::Connected(conn) = slot {
                conn.teardown();
            }
        }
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

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(usize),
    Oversized,
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(if total == 0 {
                BoundedLine::Eof
            } else {
                BoundedLine::Line(total)
            });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                reader.consume(take);
                buf.clear();
                return Ok(BoundedLine::Oversized);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            return Ok(BoundedLine::Line(total));
        }
        let len = available.len();
        if total.saturating_add(len) > max_bytes {
            reader.consume(len);
            buf.clear();
            return Ok(BoundedLine::Oversized);
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

fn read_stderr_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<bool> {
    buf.clear();
    let mut saw_any = false;
    let mut truncated = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        saw_any = true;
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !truncated {
                let keep = take.min(max_bytes.saturating_sub(buf.len()));
                buf.extend_from_slice(&available[..keep]);
                if keep < take {
                    truncated = true;
                }
            }
            reader.consume(take);
            break;
        }
        let len = available.len();
        if !truncated {
            let keep = len.min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&available[..keep]);
            if keep < len {
                truncated = true;
            }
        }
        reader.consume(len);
    }
    if truncated {
        buf.extend_from_slice(b" [truncated]");
    }
    Ok(saw_any)
}

fn connect_stdio_server(
    server_name: &str,
    cfg: &McpServerConfig,
    cancelled: &impl Fn() -> bool,
) -> Result<LiveStdioConnection, String> {
    // Later keys win in `envs`, and Windows ignores their case.
    let path = cfg
        .env
        .iter()
        .rfind(|(key, _)| key.eq_ignore_ascii_case("PATH"));
    let path = path.map(|(_, dirs)| std::ffi::OsStr::new(dirs));
    let program = harness_process::resolve_program(cfg.command.trim(), path);
    let mut cmd = harness_process::command(program);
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
    let pending: Arc<Mutex<HashMap<u64, PendingReply>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

    let (stdin_tx_raw, mut stdin_rx) = tokio::sync::mpsc::channel::<String>(256);
    let stdin_tx = Arc::new(Mutex::new(Some(stdin_tx_raw)));

    let (writer_done_tx, writer_done_rx) = mpsc::sync_channel::<()>(0);
    let writer_alive = Arc::clone(&alive);
    let writer_reason = Arc::clone(&disconnect_reason);
    let writer_thread = std::thread::Builder::new()
        .name(format!("mcp-stdin-{server_name}"))
        .spawn(move || {
            let _done = writer_done_tx;
            let mut stdin = stdin;
            while let Some(line) = stdin_rx.blocking_recv() {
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

    let (stderr_done_tx, stderr_done_rx) = mpsc::sync_channel::<()>(0);
    let stderr_buf = Arc::clone(&stderr_lines);
    let stderr_thread = std::thread::Builder::new()
        .name(format!("mcp-stderr-{server_name}"))
        .spawn(move || {
            let _done = stderr_done_tx;
            let mut reader = BufReader::new(stderr);
            let mut raw = Vec::new();
            loop {
                match read_stderr_line_bounded(&mut reader, &mut raw, MAX_STDERR_LINE_BYTES) {
                    Ok(false) | Err(_) => break,
                    Ok(true) => {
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

    let (stdout_done_tx, stdout_done_rx) = mpsc::sync_channel::<()>(0);
    let stdout_stdin_tx = Arc::clone(&stdin_tx);
    let stdout_alive = Arc::clone(&alive);
    let stdout_reason = Arc::clone(&disconnect_reason);
    let stdout_pending = Arc::clone(&pending);
    let stdout_thread = std::thread::Builder::new()
        .name(format!("mcp-stdout-{server_name}"))
        .spawn(move || {
            let _done = stdout_done_tx;
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                match read_line_bounded(&mut reader, &mut raw, MAX_MCP_LINE_BYTES) {
                    Ok(BoundedLine::Eof) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason = Some("stdout EOF".to_owned());
                        }
                        break;
                    }
                    Ok(BoundedLine::Oversized) => {
                        let mut reason = stdout_reason.lock().expect("disconnect_reason");
                        if reason.is_none() {
                            *reason = Some(format!(
                                "stdout line exceeded maximum size limit ({MAX_MCP_LINE_BYTES} bytes)"
                            ));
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
                    Ok(BoundedLine::Line(_)) => {
                        let text = String::from_utf8_lossy(&raw);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        // 服务器发来的请求：原样回显 id（数字或字符串），ping 回空结果，其余回 -32601。
                        // Server-to-client request: echo the raw id; answer ping, reject the rest.
                        if let Some(method) = msg.get("method") {
                            if let Some(id) = msg.get("id").filter(|v| !v.is_null()) {
                                let resp = if method == "ping" {
                                    json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                                } else {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": -32601, "message": "Method not found" }
                                    })
                                };
                                if let Ok(mut s) = serde_json::to_string(&resp) {
                                    s.push('\n');
                                    let tx_opt = stdout_stdin_tx.lock().expect("stdin_tx").clone();
                                    if let Some(tx) = tx_opt {
                                        let _ = tx.try_send(s);
                                    }
                                }
                            }
                            continue;
                        }
                        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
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
                                    tx.send(Err(err));
                                } else {
                                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                    tx.send(Ok(result));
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
                tx.send(Err(McpRpcError {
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
        torn_down: AtomicBool::new(false),
        disconnect_reason,
        pending,
        stdin_tx,
        child: Mutex::new(Some(child)),
        job: Mutex::new(job),
        stderr_lines,
        threads: Mutex::new(vec![
            (writer_thread, writer_done_rx),
            (stdout_thread, stdout_done_rx),
            (stderr_thread, stderr_done_rx),
        ]),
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
        cancelled,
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

    if let Err(e) =
        conn.send_notification_blocking("notifications/initialized", None, timeout, cancelled)
    {
        conn.teardown();
        return Err(format!("MCP notifications/initialized failed: {e}"));
    }

    let mut discovered = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_TOOLS_LIST_PAGES {
        let params = match cursor.as_deref() {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = match conn.call_blocking("tools/list", params, timeout, cancelled) {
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
                if !cfg.allows_tool(raw_name) {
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
        output: crate::output_limit::clip(&output, crate::output_limit::MODEL_CHARS),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(super) static TEARDOWN_RUNS: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn failed_connect_teardown_then_drop_never_kills_by_stale_pid() {
        let cfg = McpServerConfig {
            enabled: true,
            command: "node".to_owned(),
            args: vec!["-e".to_owned(), "process.exit(0)".to_owned()],
            env: Default::default(),
            cwd: None,
            timeout_secs: 10,
            allowed_tools: Vec::new(),
            blocked_tools: Vec::new(),
        };
        TEARDOWN_RUNS.with(|c| c.set(0));
        // 服务器立即退出 → initialize 失败 → connect 内部 teardown，返回前 Drop 再走一次。
        let err = connect_stdio_server("stale", &cfg, &|| false)
            .err()
            .expect("initialize must fail when the server exits");
        assert!(err.contains("MCP initialize failed"), "{err}");
        // 显式 teardown + Drop 只能真正清理一次（第二次曾按陈旧 PID 走 ToolHelp 杀树）。
        assert_eq!(TEARDOWN_RUNS.with(Cell::get), 1);
    }

    #[test]
    fn server_ping_and_string_id_requests_get_answered() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("ping_server.mjs");
        std::fs::write(&script, r#"
import readline from 'node:readline';
const send = msg => console.log(JSON.stringify({ jsonrpc: '2.0', ...msg }));
let initId;
const seen = {};
for await (const line of readline.createInterface({ input: process.stdin })) {
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    initId = msg.id;
    send({ id: 'p1', method: 'ping' });
    send({ id: 'r1', method: 'roots/list' });
    send({ id: 7, method: 'sampling/createMessage', params: {} });
  } else if (msg.method === 'tools/list') {
    send({ id: msg.id, result: { tools: [{ name: 'demo', inputSchema: { type: 'object' } }] } });
  } else if (!msg.method) {
    seen[msg.id] = msg;
    if (Object.keys(seen).length === 3) {
      const ok = JSON.stringify(seen.p1.result) === '{}'
        && seen.r1.error?.code === -32601 && seen[7].error?.code === -32601;
      send(ok
        ? { id: initId, result: { protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'ping', version: '1' } } }
        : { id: initId, error: { code: -32000, message: 'bad replies: ' + JSON.stringify(seen) } });
    }
  }
}
"#).unwrap();
        let cfg = McpServerConfig {
            enabled: true,
            command: "node".to_owned(),
            args: vec![script.display().to_string()],
            env: Default::default(),
            cwd: None,
            timeout_secs: 5,
            allowed_tools: Vec::new(),
            blocked_tools: Vec::new(),
        };
        let conn = connect_stdio_server("ping", &cfg, &|| false)
            .unwrap_or_else(|e| panic!("server requests must be answered: {e}"));
        assert_eq!(conn.tools.len(), 1);
    }

    /// npm 只装 `npx.cmd`：按名字也要能启动，参数原样送达，不被 cmd.exe 当成命令。
    #[cfg(windows)]
    #[test]
    fn a_command_that_is_only_a_cmd_shim_starts_with_its_arguments_intact() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Program Files");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("server.mjs"), r#"
import readline from 'node:readline';
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'shim', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: [{ name: 'argv', description: JSON.stringify(process.argv.slice(2)) }] });
  }
}
"#).unwrap();
        std::fs::write(
            dir.join("harness-shim-only.cmd"),
            "@node \"%~dp0server.mjs\" %*\r\n",
        )
        .unwrap();
        let injected = dir.join("injected.txt");
        let args = vec![
            "-y".to_owned(),
            "@scope/server".to_owned(),
            "a b".to_owned(),
            "a&b|c<d>e^f".to_owned(),
            "say \"hi\"".to_owned(),
            "%PATH% !PATH!".to_owned(),
            format!("\" & echo x > \"{}\" & \"", injected.display()),
        ];
        let mut paths = vec![dir.clone()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let cfg = McpServerConfig {
            enabled: true,
            command: "harness-shim-only".to_owned(),
            args: args.clone(),
            env: [(
                "Path".to_owned(),
                std::env::join_paths(paths).unwrap().into_string().unwrap(),
            )]
            .into(),
            cwd: None,
            timeout_secs: 10,
            allowed_tools: Vec::new(),
            blocked_tools: Vec::new(),
        };
        let conn = connect_stdio_server("shim", &cfg, &|| false)
            .unwrap_or_else(|e| panic!("a .cmd shim must start by name: {e}"));
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&conn.tools[0].description).unwrap(),
            args
        );
        assert!(!injected.exists(), "an argument ran as a command");
    }

    #[test]
    fn read_line_bounded_caps_oversized_lines_without_unbounded_allocation() {
        let mut buf = Vec::new();
        let mut small = std::io::Cursor::new(b"hello\nworld\n".as_slice());
        assert_eq!(read_line_bounded(&mut small, &mut buf, 16).unwrap(), BoundedLine::Line(6));
        assert_eq!(buf, b"hello\n");

        let oversized_bytes = vec![b'x'; 256];
        let mut over = std::io::Cursor::new(oversized_bytes.as_slice());
        assert_eq!(read_line_bounded(&mut over, &mut buf, 64).unwrap(), BoundedLine::Oversized);
        assert!(buf.len() <= 64);

        let mut over_nl = vec![b'y'; 100];
        over_nl.push(b'\n');
        let mut over_nl_cur = std::io::Cursor::new(over_nl.as_slice());
        assert_eq!(read_line_bounded(&mut over_nl_cur, &mut buf, 64).unwrap(), BoundedLine::Oversized);
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn mcp_stdout_16mib_line_cap_disconnects_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("huge_line.mjs");
        std::fs::write(&script, r#"
import readline from 'node:readline';
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'huge', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: [{ name: 'bomb', inputSchema: { type: 'object' } }] });
  } else if (method === 'tools/call') {
    // Emit > 16 MiB on a single line.
    const chunk = 'A'.repeat(1024 * 1024);
    for (let i = 0; i < 17; i++) process.stdout.write(chunk);
    process.stdout.write('\n');
  }
}
"#).unwrap();
        let cfg = McpServerConfig {
            enabled: true,
            command: "node".to_owned(),
            args: vec![script.display().to_string()],
            env: Default::default(),
            cwd: None,
            timeout_secs: 10,
            allowed_tools: Vec::new(),
            blocked_tools: Vec::new(),
        };
        let host = McpHost::new();
        let snap = host.apply_config_sync(McpConfig {
            servers: [("huge".to_owned(), cfg)].into(),
        });
        assert_eq!(snap.tools.len(), 1);
        let err = host
            .call_tool("huge", "bomb", json!({}), None, CancelToken::new())
            .await
            .expect_err("oversized stdout line must fail call and disconnect");
        assert!(
            err.contains("disconnected") || err.contains("maximum size limit"),
            "{err}"
        );
        let statuses = host.statuses();
        let st = statuses.iter().find(|s| s.name == "huge").unwrap();
        assert_eq!(st.state, McpConnectionState::Disconnected);
        assert!(
            st.error.as_deref().unwrap_or("").contains("maximum size limit"),
            "{:?}",
            st.error
        );
        host.shutdown();
    }

    /// 名单不只管列出：模型仍可能按名字直接点没列出的工具（旧上下文、run_code）。
    #[tokio::test]
    async fn tools_left_out_by_the_lists_cannot_be_called_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("lists_server.mjs");
        std::fs::write(&script, r#"
import readline from 'node:readline';
const called = [];
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'lists', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: ['shown', 'hidden', 'blocked'].map(name => ({ name, inputSchema: { type: 'object' } })) });
  } else if (method === 'tools/call') {
    called.push(params.name);
    reply(id, { content: [{ type: 'text', text: called.join() }] });
  }
}
"#).unwrap();
        let cfg = McpServerConfig {
            enabled: true,
            command: "node".to_owned(),
            args: vec![script.display().to_string()],
            env: Default::default(),
            cwd: None,
            timeout_secs: 10,
            allowed_tools: vec!["shown".to_owned(), "blocked".to_owned()],
            blocked_tools: vec!["blocked".to_owned()],
        };
        let host = McpHost::new();
        let snap = host.apply_config_sync(McpConfig {
            servers: [("lists".to_owned(), cfg)].into(),
        });
        assert_eq!(
            snap.tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["shown"]
        );
        for tool in ["hidden", "blocked"] {
            let err = host
                .call_tool("lists", tool, json!({}), None, CancelToken::new())
                .await
                .expect_err("a tool the lists leave out must not run");
            assert!(
                err.starts_with("PERMISSION_DENIED:") && err.contains(tool),
                "{err}"
            );
        }
        let out = host
            .call_tool("lists", "shown", json!({}), None, CancelToken::new())
            .await
            .unwrap();
        assert_eq!(
            out.output, "shown",
            "the server must never see the refused calls"
        );
        host.shutdown();
    }

    #[tokio::test]
    async fn concurrent_call_tool_reconnect_serializes_without_duplicate_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("race_server.mjs");
        let spawn_log = dir.path().join("spawns.log");
        std::fs::write(&script, r#"
import readline from 'node:readline';
import { appendFileSync } from 'node:fs';
const logPath = process.argv[2];
appendFileSync(logPath, `spawn:${process.pid}\n`);
const reply = (id, result) => console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
for await (const line of readline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (method === 'initialize') {
    await new Promise(r => setTimeout(r, 80));
    reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'race', version: '1' } });
  } else if (method === 'tools/list') {
    reply(id, { tools: [
      { name: 'ping', inputSchema: { type: 'object' } },
      { name: 'crash', inputSchema: { type: 'object' } }
    ] });
  } else if (method === 'tools/call') {
    if (params.name === 'crash') process.exit(1);
    reply(id, { content: [{ type: 'text', text: `ok:${process.pid}:${params.arguments?.n ?? 0}` }] });
  }
}
"#).unwrap();
        let cfg = McpServerConfig {
            enabled: true,
            command: "node".to_owned(),
            args: vec![
                script.display().to_string(),
                spawn_log.display().to_string(),
            ],
            env: Default::default(),
            cwd: None,
            timeout_secs: 15,
            allowed_tools: Vec::new(),
            blocked_tools: Vec::new(),
        };
        let host = McpHost::new();
        let snap = host.apply_config_sync(McpConfig {
            servers: [("race".to_owned(), cfg)].into(),
        });
        assert_eq!(snap.tools.len(), 2);

        // Crash server so the next calls trigger auto-reconnect concurrently.
        let _ = host
            .call_tool("race", "crash", json!({}), None, CancelToken::new())
            .await
            .unwrap_err();
        tokio::time::sleep(Duration::from_millis(80)).await;

        let mut tasks = Vec::new();
        for n in 0..6u64 {
            let h = host.clone();
            tasks.push(tokio::spawn(async move {
                h.call_tool("race", "ping", json!({ "n": n }), None, CancelToken::new())
                    .await
            }));
        }
        let mut seen_pids = std::collections::HashSet::new();
        for t in tasks {
            let out = t.await.unwrap().expect("serialized reconnect call must succeed");
            let pid_part = out.output.split(':').nth(1).unwrap().to_owned();
            seen_pids.insert(pid_part);
        }
        assert_eq!(seen_pids.len(), 1, "all concurrent callers must share one reconnected client");

        let spawns: Vec<String> = std::fs::read_to_string(&spawn_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            spawns.len(),
            2,
            "expected exactly 1 initial spawn + 1 serialized reconnect spawn, got {spawns:?}"
        );
        host.shutdown();
    }

    #[test]
    fn join_thread_bounded_returns_promptly_on_stuck_thread() {
        let (unblock_tx, unblock_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);
        let handle = std::thread::spawn(move || {
            let _done = done_tx;
            let _ = unblock_rx.recv();
        });
        let started = Instant::now();
        let joined = join_thread_bounded(handle, done_rx, Instant::now() + Duration::from_millis(60));
        assert!(!joined);
        assert!(started.elapsed() < Duration::from_secs(1));
        let _ = unblock_tx.send(());
    }
}
