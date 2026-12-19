//! AGY official CLI bridge (`agy-bridge`), agent.md lifecycle, dual-bucket quota, and Steer/Cancel (W14).
//!
//! 只走官方 `agy` CLI（stdin/stdout stream-json），不使用 `agy acp`，不抓包/反代。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{
    BackendAck, BackendCommand, BackendEvent, CallId, ModelEvent, OpenSession, OpenedBackend,
    ProviderError, ProviderId, QuotaBucketId, RequestCapabilities, ThinkingLevel, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::{resolve_quota_bucket, BackendControl, BackendStream, BoxFuture, SessionBackendFactory};

#[path = "agy_resident.rs"]
mod resident;
pub use resident::*;
#[path = "agy_resident_stream.rs"]
mod resident_stream;
pub use resident_stream::{ResidentStdin, SpawnedAgyResident};
use resident_stream::{kill_and_remove_resident, run_resident_turn_attempt, spawn_system_resident, Residents};

/// 默认并发回合上限 / Default max concurrent agy turn processes.
pub const DEFAULT_AGY_MAX_CONCURRENT_TURNS: usize = 16;
/// 工具步活跃时 Steer/Cancel 的默认宽限期 / Default grace period while a tool step is ACTIVE.
pub const DEFAULT_TOOL_GRACE_PERIOD: Duration = Duration::from_secs(10);
/// 暴露给 agy 的 harness MCP 服务器名 / Registered MCP server name for harness.
pub const HARNESS_MCP_SERVER_NAME: &str = "harness";
/// 退出码 0 缺失结构时附带的原始输出最大样本字节数 / Max raw stdout sample bytes for SCHEMA_DRIFT.
const SCHEMA_DRIFT_SAMPLE_MAX_BYTES: usize = 2048;

/// AGY 桥接配置 / Configuration for `AgyBridge`.
#[derive(Clone, Debug)]
pub struct AgyBridgeConfig {
    /// 按真实模型 ID 覆盖容量 / Override context capacity by exact model ID.
    pub context_windows: std::collections::BTreeMap<String, u64>,
    /// 探针最长运行时间与缓存冷却 / Probe deadline and cache cooldown.
    pub usage_timeout: Duration,
    pub usage_cache_ttl: Duration,
    pub startup_timeout: Duration,
    pub idle_timeout: Duration,
    /// Output inactivity limit, combined with the (normally shorter) idle timeout.
    pub turn_timeout: Duration,
    pub agy_bin: Option<PathBuf>,
    pub agents_dir: Option<PathBuf>,
    /// 归属数据目录；无归属标记的 agent 不参与启动清理。/ Data-directory owner; unmarked agents are never startup-cleaned.
    pub agent_owner: Option<PathBuf>,
    pub brain_dir: Option<PathBuf>,
    pub mcp_config_path: Option<PathBuf>,
    pub mcp_server_script: Option<PathBuf>,
    pub max_concurrent_turns: usize,
    pub tool_grace_period: Duration,
    pub rate_limit_max_retries: usize,
    pub rate_limit_initial_backoff: Duration,
    pub auto_register_mcp: bool,
    pub extra_allow_rules: Vec<String>,
    /// 常驻交互模式 ConPTY 宿主脚本路径（默认 `bridge/agy/agy-pty.py`）。
    pub pty_script: Option<PathBuf>,
    /// Python 解释器路径（默认 `HARNESS_PYTHON_BIN` 或 `python`）。
    pub python_bin: Option<PathBuf>,
    /// `~/.gemini/antigravity-cli/settings.json` 路径（用于维护 `trustedWorkspaces`；设为 `None` 时跳过）。
    pub settings_path: Option<PathBuf>,
    /// 常驻交互模式 `--log-file` 存放目录（默认系统临时目录）。
    pub log_dir: Option<PathBuf>,
    /// 交互回合静默收尾窗口（默认 1.5s）。
    pub interactive_quiet_period: Duration,
    /// 交互错误步骤停滞超时（默认 15s）。
    pub interactive_error_stall_timeout: Duration,
    /// 常驻交互转录无进展回退超时（默认 45s）。
    pub transcript_stall_timeout: Duration,
    /// `/model <id>` 切换确认等待超时（默认 2s）。
    pub model_switch_timeout: Duration,
    /// `--conversation` 续跑日志就绪等待上限（默认 5s）。
    pub resume_ready_timeout: Duration,
    /// `Esc` 中断确认等待超时（默认 1.5s）。
    pub esc_interrupt_timeout: Duration,
    /// `transcript_full.jsonl` 轮询间隔（默认 80ms）。
    pub transcript_poll_interval: Duration,
}

impl Default for AgyBridgeConfig {
    fn default() -> Self {
        Self {
            context_windows: std::collections::BTreeMap::new(),
            usage_timeout: Duration::from_secs(20),
            usage_cache_ttl: Duration::from_secs(30),
            startup_timeout: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(30 * 60),
            turn_timeout: Duration::from_secs(30 * 60),
            agy_bin: None,
            agents_dir: default_agents_dir(),
            agent_owner: None,
            brain_dir: default_brain_dir(),
            mcp_config_path: default_mcp_config_path(),
            mcp_server_script: default_mcp_server_script(),
            max_concurrent_turns: DEFAULT_AGY_MAX_CONCURRENT_TURNS,
            tool_grace_period: DEFAULT_TOOL_GRACE_PERIOD,
            rate_limit_max_retries: 2,
            rate_limit_initial_backoff: Duration::from_millis(500),
            auto_register_mcp: true,
            extra_allow_rules: Vec::new(),
            pty_script: default_pty_script(),
            python_bin: None,
            settings_path: default_agy_settings_path(),
            log_dir: None,
            interactive_quiet_period: DEFAULT_INTERACTIVE_QUIET_PERIOD,
            interactive_error_stall_timeout: DEFAULT_INTERACTIVE_ERROR_STALL_TIMEOUT,
            transcript_stall_timeout: DEFAULT_TRANSCRIPT_STALL_TIMEOUT,
            model_switch_timeout: DEFAULT_MODEL_SWITCH_TIMEOUT,
            resume_ready_timeout: DEFAULT_RESUME_READY_TIMEOUT,
            esc_interrupt_timeout: DEFAULT_ESC_INTERRUPT_TIMEOUT,
            transcript_poll_interval: DEFAULT_TRANSCRIPT_POLL_INTERVAL,
        }
    }
}

/// 已知模型容量查询（统一查能力表）；未知模型保守为 256k / Lookup AGY capacity from unified CapabilityTable.
pub fn model_context_window(model: &str) -> u64 {
    crate::capabilities::CapabilityTable::default().agy_wire_context_window(model)
}

/// 20 MiB 交接线为 25 MiB 硬上限保留 20% / 20 MiB handoff leaves 20% before the 25 MiB hard cap.
pub fn conversation_data_bytes(root: &Path) -> u64 {
    let mut pending = vec![root.to_path_buf()];
    let mut bytes = 0u64;
    let mut visited = 0usize;
    while let Some(path) = pending.pop() {
        visited += 1;
        if visited > 4096 { return 20 * 1024 * 1024; }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue; };
        if meta.file_type().is_symlink() { continue; }
        if meta.is_file() { bytes = bytes.saturating_add(meta.len()); }
        else if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() { pending.push(entry.path()); }
        }
        if bytes >= 20 * 1024 * 1024 { break; }
    }
    bytes
}

/// 传递给子进程的每会话 MCP 端点与令牌 / Per-session MCP endpoint and token passed to `agy`.
#[derive(Clone, Default)]
pub struct AgyMcpSessionEnv {
    pub catalog_id: Option<String>,
    pub tool_definitions: Arc<[Value]>,
    pub endpoint: String,
    pub token: String,
    /// 可选工具取消句柄：仅在真正强杀进程树时取消（宽限期内保持不取消）。
    pub tool_cancel: Option<CancellationToken>,
    /// 回调更新当前活跃工具取消令牌（每次回合更新）。
    pub on_turn_tool_cancel: Option<Arc<dyn Fn(CancellationToken) + Send + Sync>>,
    pub tool_activity: crate::tool_activity::ToolActivity,
}

impl std::fmt::Debug for AgyMcpSessionEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgyMcpSessionEnv")
            .field("endpoint", &self.endpoint)
            .field("has_token", &(!self.token.is_empty()))
            .finish()
    }
}

/// `agy --print=/usage` 单个时间窗配额 / Single quota window from `agy /usage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: String,
}

/// AGY 配额桶（`agy:gemini` 或 `agy:argon`）/ Dual-bucket quota entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgyBucketQuota {
    pub bucket_id: QuotaBucketId,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
}

impl AgyBucketQuota {
    pub fn is_exhausted(&self) -> bool {
        let fh_zero = self
            .five_hour
            .as_ref()
            .is_some_and(|w| w.remaining_fraction <= 0.0);
        let wk_zero = self
            .weekly
            .as_ref()
            .is_some_and(|w| w.remaining_fraction <= 0.0);
        fh_zero || wk_zero
    }

    pub fn earliest_reset_time(&self) -> Option<&str> {
        let fh_zero = self
            .five_hour
            .as_ref()
            .filter(|w| w.remaining_fraction <= 0.0)
            .map(|w| w.reset_time.as_str());
        let wk_zero = self
            .weekly
            .as_ref()
            .filter(|w| w.remaining_fraction <= 0.0)
            .map(|w| w.reset_time.as_str());
        fh_zero
            .or(wk_zero)
            .or_else(|| self.five_hour.as_ref().map(|w| w.reset_time.as_str()))
            .or_else(|| self.weekly.as_ref().map(|w| w.reset_time.as_str()))
    }
}

/// `agy --print=/usage --output-format json` 完整快照 / Parsed AGY dual-bucket usage snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgyQuotaSnapshot {
    pub gemini: AgyBucketQuota,
    pub argon: AgyBucketQuota,
    pub raw_groups: Value,
}

impl AgyQuotaSnapshot {
    pub fn bucket_for_model(&self, model_id: &str) -> &AgyBucketQuota {
        let resolved = bucket_for_model(model_id);
        if resolved.as_str() == "agy:argon" {
            &self.argon
        } else {
            &self.gemini
        }
    }
}

/// 根据模型名解析配额桶（`4a`/`argon` -> `agy:argon`，其余 -> `agy:gemini`）。
pub fn bucket_for_model(model_id: &str) -> QuotaBucketId {
    resolve_quota_bucket(&ProviderId::new("agy"), model_id, None, None)
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

pub fn default_agents_dir() -> Option<PathBuf> {
    user_home_dir().map(|h| h.join(".gemini").join("config").join("agents"))
}

pub fn default_brain_dir() -> Option<PathBuf> {
    user_home_dir().map(|h| h.join(".gemini").join("antigravity-cli").join("brain"))
}

pub fn default_mcp_config_path() -> Option<PathBuf> {
    user_home_dir().map(|h| h.join(".gemini").join("config").join("mcp_config.json"))
}

pub fn default_mcp_server_script() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("bridge/mcp/harness-tools.mjs"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/mcp/harness-tools.mjs"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(std::fs::canonicalize(&c).unwrap_or(c));
        }
    }
    None
}

/// 解析官方 `agy` 可执行文件位置 / Resolve `agy` binary path.
pub fn resolve_agy_bin(configured: Option<&Path>) -> PathBuf {
    if let Some(p) = configured {
        return p.to_path_buf();
    }
    if let Ok(env_bin) = std::env::var("HARNESS_AGY_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local).join("agy").join("bin").join("agy.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("agy")
}

/// 会话专用 agent 目录名（`harness-<session_id>`）/ Safe session agent name.
pub fn agent_name_for_session(session_id: &str) -> String {
    let sanitized: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "harness-session".to_owned()
    } else {
        format!("harness-{trimmed}")
    }
}

/// 生成精简 `agent.md`（frontmatter 含 `excludeDefaultComponents: true`，绝不写 tools 白名单与 mcpServers）。
pub fn build_agent_markdown(
    agent_name: &str,
    system_layers: &[String],
    workspace_root: &str,
) -> String {
    build_agent_markdown_with_tools(agent_name, system_layers, workspace_root, &default_harness_tools())
}

fn default_harness_tools() -> Vec<Value> {
    harness_types::features::bridge_tool_definitions(false, true, false, false).iter()
        .map(|tool| json!({"name": tool["name"], "description": tool["description"], "inputSchema": tool["parameters"]}))
        .collect()
}

// Elide primitive types inside nested objects while retaining optionality and enum choices.
fn signature_fields(schema: &Value, typed: bool) -> String {
    let Some(properties) = schema["properties"].as_object() else { return String::new() };
    let required: Vec<_> = schema["required"].as_array().into_iter().flatten()
        .filter_map(Value::as_str).collect();
    properties.iter().map(|(name, field)| {
        let suffix = if required.contains(&name.as_str()) { "" } else { "?" };
        if typed || field.get("enum").is_some() || matches!(field["type"].as_str(), Some("array" | "object")) {
            format!("{name}{suffix}: {}", signature_type(field))
        } else {
            format!("{name}{suffix}")
        }
    }).collect::<Vec<_>>().join(", ")
}

fn signature_type(schema: &Value) -> String {
    if let Some(values) = schema["enum"].as_array() {
        return values.iter().map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))
            .collect::<Vec<_>>().join("|");
    }
    match schema["type"].as_str() {
        Some("array") => format!("[{}]", signature_type(&schema["items"])),
        Some("object") if schema["properties"].is_object() => format!("{{{}}}", signature_fields(schema, false)),
        Some(kind) => kind.to_owned(),
        None => "any".to_owned(),
    }
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    #[test]
    fn agent_parameter_table_uses_compact_schema_signatures() {
        let tools = default_harness_tools();
        let md = build_agent_markdown_with_tools("fixture", &[], ".", &tools);
        let table: String = md.lines().filter(|line| line.starts_with("  - `"))
            .map(|line| format!("{line}\n")).collect();
        let read = table.lines().find(|line| line.starts_with("  - `read(")).unwrap();
        assert!(read.contains("path: string") && read.contains("start?: integer"));
        let nested = json!({"type":"object", "properties":{
            "modes":{"type":"array","items":{"type":"object","properties":{
                "label":{"type":"string"}, "state":{"type":"string","enum":["a","b","c"]}
            },"required":["state"]}}
        },"required":["modes"]});
        assert_eq!(signature_fields(&nested, true), "modes: [{label?, state: a|b|c}]");
        let old_chars: usize = tools.iter().map(|tool| {
            let name = tool["name"].as_str().unwrap();
            format!("  - `{name}`: `{}`\n", tool["inputSchema"]).chars().count()
        }).sum();
        let new_chars = table.chars().count();
        println!("AGY tool parameter table: {old_chars} -> {new_chars} characters");
        assert!(new_chars * 3 < old_chars, "signature table must stay compact");
    }
}

fn build_agent_markdown_with_tools(
    agent_name: &str,
    system_layers: &[String],
    workspace_root: &str,
    tools: &[Value],
) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("name: {agent_name}\n"));
    out.push_str("description: Harness session execution agent (auto-generated)\n");
    out.push_str("mainAgent: true\n");
    out.push_str("excludeDefaultComponents: true\n");
    out.push_str("---\n\n");

    out.push_str(&format!("Working directory (workspace_root): {workspace_root}\n\n"));

    out.push_str("## Harness MCP Tools (call_mcp_tool)\n");
    out.push_str("You do NOT have built-in file or command execution tools. If allowed, use `call_mcp_tool` with:\n");
    out.push_str("- `ServerName`: `\"harness\"`\n");
    out.push_str("- `ToolName` and `Arguments`: use the names and parameter signatures below.\n");
    for tool in tools {
        let Some(name) = tool["name"].as_str() else { continue };
        if harness_tools::mcp::is_mcp_tool_name(name) { continue; }
        out.push_str(&format!("  - `{name}({})`\n", signature_fields(&tool["inputSchema"], true)));
    }
    if let Some(run_code) = tools.iter().find(|tool| tool["name"] == "run_code") {
        out.push_str("\nHarness `run_code` uses the `h.*` API. A separately configured `ptc/run_code` uses `tools.*`; do not mix their APIs.\n\n");
        out.push_str(run_code["description"].as_str().unwrap_or_default());
        out.push('\n');
    }
    out.push_str("All relative paths resolve inside `workspace_root`; paths outside `workspace_root` are rejected.\n");

    for layer in system_layers {
        let trimmed = layer.trim();
        if !trimmed.is_empty() {
            out.push('\n');
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

/// 写入会话专用 `<agents_dir>/harness-<session_id>/agent.md`。
pub fn write_session_agent(
    agents_dir: &Path,
    session_id: &str,
    content: &str,
) -> Result<PathBuf, ProviderError> {
    let agent_name = agent_name_for_session(session_id);
    let dir = agents_dir.join(&agent_name);
    std::fs::create_dir_all(&dir).map_err(|e| ProviderError::Transport {
        message: format!("failed to create agent dir {}: {e}", dir.display()),
        retryable: false,
    })?;
    let file = dir.join("agent.md");
    std::fs::write(&file, content).map_err(|e| ProviderError::Transport {
        message: format!("failed to write {}: {e}", file.display()),
        retryable: false,
    })?;
    Ok(file)
}

/// 删除会话专用 `<agents_dir>/harness-<session_id>` 目录。
pub fn remove_session_agent(agents_dir: &Path, session_id: &str) -> std::io::Result<()> {
    let dir = agents_dir.join(agent_name_for_session(session_id));
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// 旧接口无法证明归属，保守保留所有目录。/ Legacy callers cannot prove ownership, so preserve all directories.
pub fn cleanup_stale_harness_agents(_agents_dir: &Path) -> std::io::Result<usize> { Ok(0) }

/// 写入可验证归属；只有同数据目录且数据库已无该会话才允许启动清理。/ Record ownership; cleanup requires the same data directory and a missing DB session.
pub fn write_owned_session_agent(dir: &Path, sid: &str, content: &str, owner: Option<&Path>) -> Result<PathBuf, ProviderError> {
    let path=write_session_agent(dir,sid,content)?;
    if let Some(owner)=owner {
        let owner=std::fs::canonicalize(owner).map_err(|e|ProviderError::Protocol{message:e.to_string()})?;
        let marker=serde_json::json!({"data_dir":owner.to_string_lossy(),"session_id":sid});
        std::fs::write(path.parent().unwrap().join("harness-owner.json"),marker.to_string()).map_err(|e|ProviderError::Protocol{message:e.to_string()})?;
    }
    Ok(path)
}

/// 不删除其他数据目录、数据库内仍存在、旧版未标记或标记损坏的 agent。/ Preserve foreign, live, legacy and malformed-marker agents.
pub fn cleanup_owned_harness_agents(dir: &Path, owner: &Path, sessions: &std::collections::BTreeSet<String>) -> std::io::Result<usize> {
    if !dir.exists() {return Ok(0);}
    let owner=std::fs::canonicalize(owner)?.to_string_lossy().into_owned();
    let mut removed=0;
    for entry in std::fs::read_dir(dir)? {
        let entry=entry?;
        if !entry.file_type()?.is_dir() {continue;}
        let name=entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("harness-") {continue;}
        let marker=std::fs::read(entry.path().join("harness-owner.json")).ok().and_then(|b|serde_json::from_slice::<serde_json::Value>(&b).ok());
        let Some(marker)=marker else {continue;};
        let Some(sid)=marker["session_id"].as_str() else {continue;};
        if marker["data_dir"].as_str()!=Some(owner.as_str()) || name!=agent_name_for_session(sid) || sessions.contains(sid) {continue;}
        std::fs::remove_dir_all(entry.path())?;
        removed+=1;
    }
    Ok(removed)
}

fn normalize_path_for_compare(p: &Path) -> String {
    let mut s = p.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_owned();
    }
    #[cfg(windows)]
    {
        s = s.to_ascii_lowercase();
    }
    s
}

/// 检查 `~/.gemini/config/mcp_config.json` 是否缺失或需要更新 `harness` MCP 注册。
pub fn check_mcp_config_needs_registration(mcp_config_path: &Path, script_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(mcp_config_path) else {
        return true;
    };
    let Ok(cfg) = serde_json::from_str::<Value>(&raw) else {
        return true;
    };
    let Some(entry) = cfg.get("mcpServers").and_then(|s| s.get(HARNESS_MCP_SERVER_NAME)) else {
        return true;
    };
    if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if entry.get("command").and_then(Value::as_str) != Some("node") {
        return true;
    }
    let Some(first_arg) = entry
        .get("args")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
    else {
        return true;
    };
    normalize_path_for_compare(Path::new(first_arg)) != normalize_path_for_compare(script_path)
}

/// 确保全局 MCP 配置已注册 `harness`，仅在缺失或路径变化时调用注册回调（不动其他服务器）。
pub fn ensure_harness_mcp_registered_with<F>(
    mcp_config_path: &Path,
    script_path: &Path,
    register_fn: F,
) -> Result<bool, ProviderError>
where
    F: FnOnce(&str) -> Result<(), ProviderError>,
{
    if !check_mcp_config_needs_registration(mcp_config_path, script_path) {
        return Ok(false);
    }
    let abs = std::fs::canonicalize(script_path).unwrap_or_else(|_| script_path.to_path_buf());
    let mut formatted = abs.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = formatted.strip_prefix("//?/") {
        formatted = stripped.to_owned();
    }
    register_fn(&formatted)?;
    Ok(true)
}

/// 生成每回合 `--settings` JSON：逐个放行 `mcp(harness/<tool>)`，绝不用 `--dangerously-skip-permissions`。
pub fn build_turn_settings_json(extra_allow_rules: &[String]) -> String {
    build_turn_settings_with_tools(&default_harness_tools(), extra_allow_rules)
}

fn build_turn_settings_with_tools(tools: &[Value], extra_allow_rules: &[String]) -> String {
    let mut allow: Vec<String> = tools.iter()
        .filter_map(|tool| tool["name"].as_str())
        .map(|t| format!("mcp({HARNESS_MCP_SERVER_NAME}/{t})"))
        .collect();
    for rule in extra_allow_rules {
        if !allow.iter().any(|existing| existing == rule) {
            allow.push(rule.clone());
        }
    }
    json!({
        "permissions": {
            "allow": allow
        }
    })
    .to_string()
}

/// 构造单回合 `agy` CLI 参数（必须显式 `--model`，`--print=` 必须空值）。
pub fn build_turn_argv(
    model_id: &str,
    agent_name: &str,
    conversation_id: Option<&str>,
    settings_json: &str,
) -> Result<Vec<String>, ProviderError> {
    if model_id.trim().is_empty() {
        return Err(ProviderError::Protocol {
            message: "agy-bridge requires explicit --model to avoid Argon default".to_owned(),
        });
    }
    let mut args = vec![
        "--print=".to_owned(),
        "--input-format".to_owned(),
        "stream-json".to_owned(),
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--model".to_owned(),
        model_id.to_owned(),
        "--agent".to_owned(),
        agent_name.to_owned(),
    ];
    if let Some(conv) = conversation_id.filter(|s| !s.trim().is_empty()) {
        args.push("--conversation".to_owned());
        args.push(conv.to_owned());
    }
    args.push("--settings".to_owned());
    args.push(settings_json.to_owned());
    Ok(args)
}

/// 编码经 stdin 发送的一行 user 事件 / Encode single-line NDJSON user prompt for stdin.
pub fn encode_stdin_user_message(prompt: &str) -> String {
    let mut line = serde_json::to_string(&json!({
        "event": "user",
        "message": { "content": prompt }
    }))
    .unwrap_or_else(|_| "{\"event\":\"user\",\"message\":{\"content\":\"\"}}".to_owned());
    line.push('\n');
    line
}

/// 被中断后的续接前缀 / Prefix prepended on the resumed turn after user interruption.
pub fn format_interrupted_resume_prefix(
    last_active_tool: Option<&str>,
    new_prompt: &str,
) -> String {
    let tool = last_active_tool
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("无");
    format!(
        "上一回合被用户中断，最后活跃工具为 {tool}，不要盲目重跑非幂等命令。\n\n{new_prompt}"
    )
}

/// 解析 `agy --print=/usage --output-format json` 输出为 `agy:gemini` 与 `agy:argon` 双桶。
pub fn parse_agy_usage_json(raw: &str) -> Result<AgyQuotaSnapshot, ProviderError> {
    let v: Value = serde_json::from_str(raw.trim()).map_err(|e| ProviderError::Protocol {
        message: format!("failed to parse agy /usage json: {e}"),
    })?;
    let cmd_name = v
        .get("command")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str);
    if cmd_name != Some("usage") {
        return Err(ProviderError::Protocol {
            message: format!("unexpected /usage command response: {cmd_name:?}"),
        });
    }
    let groups = v
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::Protocol {
            message: "agy /usage output missing command.data.groups".to_owned(),
        })?;

    let mut gemini = AgyBucketQuota {
        bucket_id: QuotaBucketId::new("agy:gemini"),
        five_hour: None,
        weekly: None,
    };
    let mut argon = AgyBucketQuota {
        bucket_id: QuotaBucketId::new("agy:argon"),
        five_hour: None,
        weekly: None,
    };

    let mut unknown_gemini=false;
    let mut unknown_argon=false;
    for group in groups {
        let gname = group.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for b in buckets {
            let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            let name = b.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
            let window = b.get("window").and_then(Value::as_str).unwrap_or("").to_owned();
            // 同桶字段漂移时保守标整桶未知，不拿另一个窗口冒充 / Mark the bucket unknown on schema drift, never substitute a different window.
            let Some(remaining_fraction) = b.get("remaining_fraction").and_then(Value::as_f64)
                .filter(|n| n.is_finite() && (0.0..=1.0).contains(n)) else {
                    if gname.to_ascii_lowercase().contains("argon") || id.contains("argon") {unknown_argon=true;}
                    else if gname.to_ascii_lowercase().contains("gemini") || id.contains("gemini") {unknown_gemini=true;}
                    continue;
                };
            let reset_time = b
                .get("reset_time")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let qw = QuotaWindow {
                id: id.clone(),
                name,
                window: window.clone(),
                remaining_fraction,
                reset_time,
            };

            if gname.eq_ignore_ascii_case("Gemini Models")
                || id.starts_with("gemini-5h")
                || id == "gemini-weekly"
            {
                if window == "5h" || id.contains("5h") {
                    gemini.five_hour = Some(qw);
                } else if window == "weekly" || id.contains("weekly") {
                    gemini.weekly = Some(qw);
                }
            } else if gname.to_ascii_lowercase().contains("argon") || id.contains("argon") {
                if window == "5h" || id.contains("5h") {
                    argon.five_hour = Some(qw);
                } else {
                    argon.weekly = Some(qw);
                }
            }
        }
    }

    if unknown_gemini {gemini.five_hour=None;gemini.weekly=None;}
    if unknown_argon {argon.five_hour=None;argon.weekly=None;}
    Ok(AgyQuotaSnapshot {
        gemini,
        argon,
        raw_groups: Value::Array(groups.clone()),
    })
}

/// Best-effort 只读尾随 `transcript_full.jsonl` 中的思考正文（不写文件、不阻塞）。
pub fn read_new_thinking_from_transcript(
    brain_dir: &Path,
    conv_id: &str,
    seen_steps: &mut HashSet<u64>,
) -> Vec<String> {
    collect_thinking(&mut IncrementalTranscriptReader::new(), brain_dir, conv_id, seen_steps)
}

fn collect_thinking(reader: &mut IncrementalTranscriptReader, brain_dir: &Path, conv_id: &str, seen_steps: &mut HashSet<u64>) -> Vec<String> {
    reader.refresh(brain_dir, conv_id);
    let mut out = Vec::new();
    for v in reader.steps.drain(..) {
        let step_idx = v
            .get("step_index")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        if step_idx != u64::MAX && seen_steps.contains(&step_idx) {
            continue;
        }
        let thinking = AgyStreamParser::extract_step_thinking(&v);
        if let Some(text) = thinking {
            if step_idx != u64::MAX {
                seen_steps.insert(step_idx);
            }
            out.push(text.to_owned());
        }
    }
    out
}

/// 将 `call_mcp_tool`（或直接内置名）还原为 harness 工具名与参数。
pub fn restore_mcp_tool_call(raw_name: &str, params: &Value) -> (String, Value) {
    if raw_name == "call_mcp_tool" {
        let server = params
            .get("ServerName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tool = params
            .get("ToolName")
            .and_then(Value::as_str)
            .unwrap_or("call_mcp_tool");
        let args = params
            .get("Arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if server == HARNESS_MCP_SERVER_NAME || server.is_empty() {
            (harness_tools::mcp::restore_legacy_anode_tool_name(tool), args)
        } else {
            (format!("{server}/{tool}"), args)
        }
    } else {
        let name = raw_name.strip_prefix("mcp_harness_").unwrap_or(raw_name);
        (harness_tools::mcp::restore_legacy_anode_tool_name(name), params.clone())
    }
}

fn is_rate_limit_text(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("resource_exhausted")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota exceeded")
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn tail_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[cfg(test)]
mod tail_tests {
    use super::*;

    #[test]
    fn stderr_tail_respects_utf8_boundaries() {
        // 9000 bytes; the naive cut at len - 8192 lands inside a character.
        let cjk = "中".repeat(3000);
        let tail = tail_utf8_bytes(&cjk, 8192);
        assert!(tail.len() <= 8192 && tail.ends_with('中'));
        let lossy = String::from_utf8_lossy(&[0xFF; 9000]).into_owned();
        let tail = tail_utf8_bytes(&lossy, 8192);
        assert!(tail.len() <= 8192 && tail.chars().all(|c| c == '\u{FFFD}'));
        assert_eq!(tail_utf8_bytes("short", 8192), "short");
    }
}

/// 无状态/流式 `agy` `stream-json` 解析器 / Stateful parser for `agy` stream-json output lines.
pub struct AgyStreamParser {
    model_id: String,
    agy_version: String,
    brain_dir: Option<PathBuf>,
    pub conversation_id: Option<String>,
    pub saw_init: bool,
    pub saw_result: bool,
    pub emitted_finished: bool,
    emitted_conv_checkpoint: bool,
    emitted_text_any: bool,
    /// 本回合是否已有工具步骤进入 ACTIVE/DONE/ERROR（即已产生副作用）。
    /// Whether any tool step reached ACTIVE/DONE/ERROR in this turn (side effects exist).
    pub had_tool_step: bool,
    pub active_tool: Option<String>,
    pub last_active_tool: Option<String>,
    pub last_tool_command: Option<String>,
    pub denied_actions: Vec<Value>,
    pub rate_limited_message: Option<String>,
    seen_thinking_steps: HashSet<u64>,
    thinking_reader: IncrementalTranscriptReader,
    scoped_usage: bool,
    rate_limited_summary: Option<TokenUsage>,
    interactive_usage_sum: Option<TokenUsage>,
    raw_sample: String,
}

impl AgyStreamParser {
    pub fn new(
        model_id: impl Into<String>,
        agy_version: impl Into<String>,
        brain_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            model_id: model_id.into(),
            agy_version: agy_version.into(),
            brain_dir,
            conversation_id: None,
            saw_init: false,
            saw_result: false,
            emitted_finished: false,
            emitted_conv_checkpoint: false,
            emitted_text_any: false,
            had_tool_step: false,
            active_tool: None,
            last_active_tool: None,
            last_tool_command: None,
            denied_actions: Vec::new(),
            rate_limited_message: None,
            seen_thinking_steps: HashSet::new(),
            thinking_reader: IncrementalTranscriptReader::new(),
            scoped_usage: false,
            rate_limited_summary: None,
            interactive_usage_sum: None,
            raw_sample: String::new(),
        }
    }

    pub(super) fn extract_step_thinking(v: &Value) -> Option<&str> {
        v.get("thinking")
            .or_else(|| v.get("thought"))
            .or_else(|| v.get("thinking_text"))
            .or_else(|| v.get("reasoning"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn poll_thinking(&mut self) -> Vec<Result<BackendEvent,ProviderError>> {
        match (self.brain_dir.as_deref(),self.conversation_id.as_deref()) {
            (Some(root),Some(cid))=>collect_thinking(&mut self.thinking_reader,root,cid,&mut self.seen_thinking_steps).into_iter()
                .map(|text|Ok(BackendEvent::Model(ModelEvent::ReasoningDelta{text}))).collect(),
            _=>Vec::new(),
        }
    }

    fn append_raw_sample(&mut self, line: &str) {
        if self.raw_sample.len() >= SCHEMA_DRIFT_SAMPLE_MAX_BYTES {
            return;
        }
        let rem = SCHEMA_DRIFT_SAMPLE_MAX_BYTES - self.raw_sample.len();
        if line.len() < rem {
            self.raw_sample.push_str(line);
            self.raw_sample.push('\n');
        } else {
            self.raw_sample.push_str(&truncate_utf8_bytes(line, rem));
        }
    }

    pub(super) fn maybe_capture_conv(
        &mut self,
        conv: Option<&str>,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        let Some(c) = conv.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if self.conversation_id.is_none() {
            self.conversation_id = Some(c.to_owned());
        }
        if !self.emitted_conv_checkpoint {
            self.emitted_conv_checkpoint = true;
            out.push(Ok(BackendEvent::CheckpointCaptured {
                backend_checkpoint_ref: c.to_owned(),
            }));
        }
    }

    fn map_usage(&self, u: &Value) -> TokenUsage {
        let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read_tokens = u.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0);
        let thinking_tokens = u.get("thinking_tokens").and_then(Value::as_u64);
        TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens: 0,
            reasoning_tokens: thinking_tokens,
            cache_write_known: false,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            quota_bucket_id: Some(bucket_for_model(&self.model_id)),
        }
    }

    fn emit_reasoning_step(
        &mut self,
        step_index: u64,
        text: &str,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if step_index != u64::MAX && !self.seen_thinking_steps.insert(step_index) {
            return;
        }
        out.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta {
            text: trimmed.to_owned(),
        })));
    }

    fn emit_text_delta(
        &mut self,
        text: &str,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if text.is_empty() {
            return;
        }
        self.emitted_text_any = true;
        out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta {
            text: text.to_owned(),
        })));
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_tool_step(
        &mut self,
        call_suffix: Option<usize>,
        step_index: u64,
        raw_tool: &str,
        params: &Value,
        state: &str,
        error_msg: Option<&str>,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        let conv_prefix = self.conversation_id.as_deref().unwrap_or("unknown");
        let call_id = match call_suffix {
            Some(idx) if idx > 0 => CallId::new(format!("{conv_prefix}:{step_index}:{idx}")),
            _ => CallId::new(format!("{conv_prefix}:{step_index}")),
        };
        if let Some(cmd_line) = params.get("CommandLine").and_then(Value::as_str) {
            self.last_tool_command = Some(cmd_line.to_owned());
        }
        let (restored_name, restored_input) = restore_mcp_tool_call(raw_tool, params);
        if state == "ACTIVE" || state == "DONE" || state == "ERROR" {
            self.had_tool_step = true;
        }
        if state == "ACTIVE" {
            self.active_tool = Some(restored_name.clone());
            self.last_active_tool = Some(restored_name.clone());
            out.push(Ok(BackendEvent::Model(ModelEvent::ToolCall {
                call_id,
                name: restored_name,
                input: restored_input,
            })));
        } else if state == "DONE" || state == "ERROR" {
            self.active_tool = None;
            if state == "ERROR" {
                if let Some(msg) = error_msg {
                    if is_rate_limit_text(msg) {
                        self.rate_limited_message = Some(msg.to_owned());
                    }
                }
            }
        }
    }

    fn usage_event(&self, usage: TokenUsage, turn_total: bool) -> BackendEvent {
        if self.scoped_usage {
            BackendEvent::AgyUsage { usage, turn_total }
        } else {
            // Preserve the existing per-step and turn usage stream for main sessions.
            BackendEvent::Model(ModelEvent::Usage { usage })
        }
    }

    fn emit_turn_success(
        &mut self,
        fallback_response: Option<&str>,
        summary_usage: Option<TokenUsage>,
        poll_transcript_thinking: bool,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        self.saw_result = true;
        self.emitted_finished = true;
        self.rate_limited_message = None;
        self.rate_limited_summary = None;
        if !self.emitted_text_any {
            if let Some(resp) = fallback_response {
                self.emit_text_delta(resp, out);
            }
        }
        if let Some(usage) = summary_usage {
            out.push(Ok(self.usage_event(usage, true)));
        }
        if poll_transcript_thinking {
            out.extend(self.poll_thinking());
        }
        out.push(Ok(BackendEvent::Model(ModelEvent::Finished {
            finish_reason: "stop".to_owned(),
            native_finish_reason: Some("SUCCESS".to_owned()),
        })));
    }

    fn emit_turn_failure(
        &mut self,
        status: &str,
        err_msg: &str,
        summary_usage: Option<TokenUsage>,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        self.saw_result = true;
        if is_rate_limit_text(err_msg) {
            self.rate_limited_message = Some(err_msg.to_owned());
            // The runner settles this summary only if there is no replacement attempt.
            self.rate_limited_summary = summary_usage;
        } else if let Some(usage) = summary_usage {
            out.push(Ok(self.usage_event(usage, true)));
        }
        out.push(Err(ProviderError::Protocol {
            message: format!("agy turn failed (status={status}): {err_msg}"),
        }));
    }

    /// 喂入 `transcript_full.jsonl` 单步对象，复用 `stream-json` 同一套事件与工具还原逻辑。
    pub fn feed_transcript_step(
        &mut self,
        conv_id: Option<&str>,
        step: &Value,
    ) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        self.maybe_capture_conv(conv_id, &mut out);
        if self.conversation_id.is_some() {
            self.saw_init = true;
        }
        if is_transcript_error_step(step) {
            let err = step
                .get("error")
                .and_then(Value::as_str)
                .or_else(|| step.get("error").and_then(|e| e.get("message")).and_then(Value::as_str))
                .or_else(|| step.get("content").and_then(Value::as_str))
                .unwrap_or("");
            if is_rate_limit_text(err) {
                self.rate_limited_message = Some(err.to_owned());
            }
            return out;
        }
        let is_done_model = step.get("source").and_then(Value::as_str) == Some("MODEL")
            && step.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
            && step.get("status").and_then(Value::as_str) == Some("DONE");
        if !is_done_model {
            return out;
        }

        let step_index = step.get("step_index").and_then(Value::as_u64).unwrap_or(0);
        if let Some(thought) = Self::extract_step_thinking(step) {
            self.emit_reasoning_step(step_index, thought, &mut out);
        }
        if let Some(content) = step.get("content").and_then(Value::as_str) {
            self.emit_text_delta(content, &mut out);
        }
        if let Some(tool_calls) = step.get("tool_calls").and_then(Value::as_array) {
            for (idx, tc) in tool_calls.iter().enumerate() {
                let raw_tool = tc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let params = tc
                    .get("args")
                    .or_else(|| tc.get("parameters"))
                    .unwrap_or(&Value::Null);
                self.emit_tool_step(Some(idx), step_index, raw_tool, params, "ACTIVE", None, &mut out);
                self.active_tool = None;
            }
        }
        if step.get("input_tokens").is_some()
            || step.get("output_tokens").is_some()
            || step.get("cache_read_tokens").is_some()
            || step.get("thinking_tokens").is_some()
        {
            let u = self.map_usage(step);
            match &mut self.interactive_usage_sum {
                None => self.interactive_usage_sum = Some(u.clone()),
                Some(acc) => {
                    acc.input_tokens = acc.input_tokens.saturating_add(u.input_tokens);
                    acc.output_tokens = acc.output_tokens.saturating_add(u.output_tokens);
                    acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(u.cache_read_tokens);
                    acc.reasoning_tokens = match (acc.reasoning_tokens, u.reasoning_tokens) {
                        (Some(a), Some(b)) => Some(a.saturating_add(b)),
                        (a, b) => a.or(b),
                    };
                }
            }
            out.push(Ok(BackendEvent::Model(ModelEvent::Usage { usage: u })));
        }
        out
    }

    /// 结束 `transcript_full.jsonl` 交互回合，发出汇总 `Usage` 与 `Finished`。
    pub fn finish_transcript_turn(
        &mut self,
        conv_id: Option<&str>,
        final_text: Option<&str>,
    ) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        self.maybe_capture_conv(conv_id, &mut out);
        let summary = self.interactive_usage_sum.take();
        self.emit_turn_success(final_text, summary, false, &mut out);
        out
    }

    /// 喂入一行 JSONL，返回映射出的 `BackendEvent` 列表。
    pub fn feed_line(&mut self, line: &str) -> Vec<Result<BackendEvent, ProviderError>> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        self.append_raw_sample(trimmed);

        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        let Some(event_name) = v.get("event").and_then(Value::as_str) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        match event_name {
            "init" => {
                self.saw_init = true;
                self.maybe_capture_conv(v.get("conversation_id").and_then(Value::as_str), &mut out);
            }
            "step_update" => {
                let Some(su) = v.get("step_update") else {
                    return out;
                };
                self.maybe_capture_conv(su.get("conversation_id").and_then(Value::as_str), &mut out);
                let step_type = su.get("step_type").and_then(Value::as_str).unwrap_or("");
                let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                let step_index = su.get("step_index").and_then(Value::as_u64).unwrap_or(0);

                match step_type {
                    "agent_response" => {
                        if state == "ACTIVE" || state == "DONE" {
                            if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                                self.emit_text_delta(delta, &mut out);
                            }
                        }
                        if state == "DONE" {
                            out.extend(self.poll_thinking());
                            // 逐步 usage 仅用于实时显示；回合汇总在 `result` 处发出。
                            if let Some(u) = su.get("usage") {
                                out.push(Ok(self.usage_event(self.map_usage(u), false)));
                            }
                        }
                    }
                    "tool" => {
                        let info = su.get("tool_info").unwrap_or(&Value::Null);
                        let raw_tool = su
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .or_else(|| info.get("name").and_then(Value::as_str))
                            .unwrap_or("tool");
                        let params = info.get("parameters").unwrap_or(&Value::Null);
                        let err_msg = info
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str);
                        self.emit_tool_step(None, step_index, raw_tool, params, state, err_msg, &mut out);
                    }
                    _ => {}
                }
            }
            "result" => {
                self.saw_result = true;
                let Some(res) = v.get("result") else {
                    return out;
                };
                self.maybe_capture_conv(res.get("conversation_id").and_then(Value::as_str), &mut out);
                let summary_usage = res.get("usage")
                    .filter(|u| !self.scoped_usage || u.is_object())
                    .map(|u| self.map_usage(u));

                let denied = res
                    .get("denied_actions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !denied.is_empty() {
                    self.denied_actions = denied.clone();
                    let summary: Vec<String> = denied
                        .iter()
                        .map(|d| {
                            let act = d.get("action").and_then(Value::as_str).unwrap_or("unknown");
                            let disp = d
                                .get("display_name")
                                .and_then(Value::as_str)
                                .unwrap_or(act);
                            format!("{act}({disp})")
                        })
                        .collect();
                    let cmd_hint = self
                        .last_tool_command
                        .as_deref()
                        .map(|c| format!("; command={c}"))
                        .unwrap_or_default();
                    out.push(Ok(BackendEvent::Warning {
                        message: format!("DENIED_ACTIONS: [{}]{cmd_hint}", summary.join(", ")),
                    }));
                    if let Some(usage) = summary_usage {
                        out.push(Ok(self.usage_event(usage, true)));
                    }
                    out.push(Ok(BackendEvent::Model(ModelEvent::Finished {
                        finish_reason: "denied".to_owned(),
                        native_finish_reason: Some("denied_actions".to_owned()),
                    })));
                    return out;
                }

                let status = res.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "SUCCESS" {
                    let err_msg = res
                        .get("error")
                        .and_then(Value::as_str)
                        .or_else(|| res.get("response").and_then(Value::as_str))
                        .unwrap_or(status)
                        .to_owned();
                    let failure_usage = if self.scoped_usage { summary_usage } else { None };
                    self.emit_turn_failure(status, &err_msg, failure_usage, &mut out);
                    return out;
                }

                self.emit_turn_success(
                    res.get("response").and_then(Value::as_str),
                    summary_usage,
                    true,
                    &mut out,
                );
            }
            _ => {}
        }
        out
    }

    /// 进程退出时收尾判定（Interrupted / SCHEMA_DRIFT / 异常退出）。
    pub fn finish_on_exit(
        &mut self,
        exit_code: Option<i32>,
        we_killed: bool,
        stderr: &str,
    ) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        let has_init_or_conv = self.saw_init || self.conversation_id.is_some();

        if we_killed && !self.saw_result {
            out.push(Ok(BackendEvent::StateChanged {
                state: "interrupted".to_owned(),
            }));
            out.push(Err(ProviderError::Cancelled));
            return out;
        }

        if exit_code == Some(0) && (!has_init_or_conv || !self.saw_result) {
            let mut missing = Vec::new();
            if !has_init_or_conv {
                missing.push("init/conversation_id");
            }
            if !self.saw_result {
                missing.push("result");
            }
            let sample = truncate_utf8_bytes(&self.raw_sample, SCHEMA_DRIFT_SAMPLE_MAX_BYTES);
            out.push(Err(ProviderError::Protocol {
                message: format!(
                    "SCHEMA_DRIFT (agy {}): exit 0 missing {}; sample={}",
                    self.agy_version,
                    missing.join(" & "),
                    sample
                ),
            }));
            return out;
        }

        if !self.saw_result {
            if is_rate_limit_text(stderr) {
                self.rate_limited_message = Some(stderr.to_owned());
            }
            let tail: String = stderr
                .chars()
                .rev()
                .take(400)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            out.push(Err(ProviderError::Protocol {
                message: format!(
                    "agy exited ({exit_code:?}) without result (agy {}): {tail}",
                    self.agy_version
                ),
            }));
        }
        out
    }
}

/// 进程树终止 / Kill process tree（共享实现在 harness-process）。
pub use harness_process::kill_process_tree;

/// 抽象进程执行接口，便于单元测试注入假 `agy` 进程与 `/usage` 输出。
pub trait AgyCommandRunner: Send + Sync + 'static {
    fn version(&self, agy_bin: &Path) -> Result<String, ProviderError>;
    fn usage(&self, agy_bin: &Path) -> Result<String, ProviderError>;
    /// 测试 runner 可复用即时结果；真实进程必须尊重取消与截止时间 / Test runners may return immediately; real processes enforce cancellation/deadline.
    fn usage_controlled(&self, agy_bin: &Path, cancel: &CancellationToken, _timeout: Duration) -> Result<String, ProviderError> {
        if cancel.is_cancelled() { return Err(ProviderError::Cancelled); }
        self.usage(agy_bin)
    }
    fn mcp_add(&self, agy_bin: &Path, script_path: &str) -> Result<(), ProviderError>;
    fn spawn_turn(
        &self,
        agy_bin: &Path,
        args: &[String],
        cwd: &Path,
        stdin_payload: &str,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError>;
    /// An error must mean AGY could not have received an argv-supplied prompt.
    fn spawn_resident(
        &self,
        _agy_bin: &Path,
        _args: &[String],
        _cwd: &Path,
        _env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        Err(ProviderError::Transport { message: "resident stream mode not supported by this runner".into(), retryable: true })
    }
}

pub struct SpawnedAgyTurn {
    pub pid: u32,
    pub stdout_lines: mpsc::UnboundedReceiver<String>,
    pub stderr_handle: std::thread::JoinHandle<String>,
    pub wait_handle: std::thread::JoinHandle<Option<i32>>,
    pub kill_fn: Box<dyn Fn(u32) + Send + Sync>,
}

/// 拥有 Child 直到 wait 回收；取消后先杀树再回收输出 / Own Child until reaped; kill tree before joining pipe readers.
pub fn run_usage_command(build: impl Fn() -> Command, cancel: &CancellationToken, timeout: Duration) -> Result<String, ProviderError> {
    if cancel.is_cancelled() { return Err(ProviderError::Cancelled); }
    let command=|| {
        let mut cmd=build();cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        { use std::os::unix::process::CommandExt; cmd.process_group(0); }
        cmd
    };
    // 独立 Job 保证父进程先退出时也能回收持有管道的后代 / A dedicated job also kills descendants after the root exits.
    #[cfg(windows)]
    let job=harness_tools::JobObject::new().map_err(|e|ProviderError::Transport {message:format!("usage job unavailable: {e}"),retryable:true})?;
    #[cfg(windows)]
    let spawned=harness_tools::spawn_in_job(&mut command(),&job);
    #[cfg(not(windows))]
    let spawned=crate::process_job::spawn_child(command);
    let mut child=spawned.map_err(|e|ProviderError::Transport {message:format!("failed to spawn usage: {e}"),retryable:true})?;
    let pid=child.id();
    let stdout=child.stdout.take(); let stderr=child.stderr.take();
    let read_pipe=|pipe: Option<std::process::ChildStdout>| {
        let mut bytes=Vec::new(); if let Some(mut pipe)=pipe {let _=pipe.read_to_end(&mut bytes);} bytes
    };
    let out=std::thread::spawn(move ||read_pipe(stdout));
    let err=std::thread::spawn(move || {let mut bytes=Vec::new(); if let Some(mut pipe)=stderr {let _=pipe.read_to_end(&mut bytes);} bytes});
    let deadline=std::time::Instant::now()+timeout;
    let mut failure=None;
    let terminate=|| {
        #[cfg(windows)]
        if job.terminate(1).is_ok() {return;}
        // Unix 也按独立进程组终止，覆盖父进程先退出的情形 / Kill the Unix process group even when its root has exited.
        #[cfg(unix)]
        { let _=harness_process::command("kill").args(["-KILL", "--", &format!("-{pid}")]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
        kill_process_tree(pid);
    };
    let status=loop {
        if cancel.is_cancelled() || std::time::Instant::now()>=deadline {
            failure=Some(if cancel.is_cancelled() {ProviderError::Cancelled} else {ProviderError::Transport {message:"agy usage deadline exceeded".into(),retryable:true}});
            terminate(); let _=child.kill(); break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(status)) if out.is_finished() && err.is_finished() => break Some(status),
            Ok(_) => {},
            Err(e) => {failure=Some(ProviderError::Transport {message:e.to_string(),retryable:true});terminate();let _=child.kill();break child.wait().ok();}
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout=out.join().unwrap_or_default(); let stderr=err.join().unwrap_or_default();
    // 正常退出也清理后台后代，并等待 Job 清空 / Successful roots must also leave no background descendants.
    #[cfg(windows)]
    {
        let _=job.terminate(1);
        let reap_deadline=std::time::Instant::now()+Duration::from_secs(2);
        while job.active_process_count().unwrap_or(0)>0 && std::time::Instant::now()<reap_deadline {std::thread::sleep(Duration::from_millis(5));}
    }
    if let Some(error)=failure {return Err(error);}
    if !status.is_some_and(|s|s.success()) {return Err(ProviderError::Transport {message:format!("agy usage failed: {}",String::from_utf8_lossy(&stderr)),retryable:true});}
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub struct SystemAgyCommandRunner;

impl AgyCommandRunner for SystemAgyCommandRunner {
    fn version(&self, agy_bin: &Path) -> Result<String, ProviderError> {
        run_usage_command(|| {let mut cmd=harness_process::command(agy_bin);cmd.arg("--version");cmd}, &CancellationToken::new(),Duration::from_secs(10))
    }

    fn usage(&self, agy_bin: &Path) -> Result<String, ProviderError> {
        self.usage_controlled(agy_bin, &CancellationToken::new(), Duration::from_secs(20))
    }

    fn usage_controlled(&self, agy_bin: &Path, cancel: &CancellationToken, timeout: Duration) -> Result<String, ProviderError> {
        run_usage_command(|| {
            let mut cmd=harness_process::command(agy_bin);
            cmd.args(["--print=/usage", "--output-format", "json"]);
            cmd
        }, cancel, timeout)
    }

    fn mcp_add(&self, agy_bin: &Path, script_path: &str) -> Result<(), ProviderError> {
        run_usage_command(|| {let mut cmd=harness_process::command(agy_bin);cmd.args(["mcp","add",HARNESS_MCP_SERVER_NAME,"node",script_path]);cmd}, &CancellationToken::new(),Duration::from_secs(10)).map(|_|())
    }

    fn spawn_turn(
        &self,
        agy_bin: &Path,
        args: &[String],
        cwd: &Path,
        stdin_payload: &str,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        // 子进程统一在 kill-on-close Job Object 内启动：即使服务被强杀也由 OS 清理整棵进程树。
        let build_cmd = || {
            let mut cmd = harness_process::command(agy_bin);
            cmd.args(args)
                .current_dir(cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (k, v) in env_vars {
                cmd.env(k, v);
            }
            cmd
        };
        let mut child: Child = crate::process_job::spawn_child(build_cmd).map_err(|e| {
            ProviderError::Transport {
                message: format!("failed to spawn agy ({}): {e}", agy_bin.display()),
                retryable: false,
            }
        })?;
        let pid = child.id();

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(stdin_payload.as_bytes());
            let _ = stdin.flush();
            drop(stdin);
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, rx) = mpsc::unbounded_channel();

        std::thread::spawn(move || {
            if let Some(out) = stdout {
                let mut reader = BufReader::new(out);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if tx.send(line.clone()).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let stderr_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut err) = stderr {
                let _ = err.read_to_end(&mut buf);
            }
            tail_utf8_bytes(&String::from_utf8_lossy(&buf), 8192).to_owned()
        });

        let wait_handle = std::thread::spawn(move || child.wait().ok().and_then(|st| st.code()));

        Ok(SpawnedAgyTurn {
            pid,
            stdout_lines: rx,
            stderr_handle,
            wait_handle,
            kill_fn: Box::new(kill_process_tree),
        })
    }

    fn spawn_resident(
        &self, agy_bin: &Path, args: &[String], cwd: &Path, env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        spawn_system_resident(agy_bin, args, cwd, env_vars)
    }
}

#[derive(Clone, Debug)]
struct AgySessionState {
    #[allow(dead_code)]
    session_id: String,
    model_id: String,
    thinking: ThinkingLevel,
    workspace_root: String,
    system_layers: Vec<String>,
    conversation_id: Option<String>,
    was_interrupted: bool,
    last_active_tool: Option<String>,
    pending_steer_text: Option<String>,
    extra_allow_rules: Vec<String>,
}

#[derive(Clone)]
struct ActiveTurnControl {
    run_id: String,
    cancel_tx: mpsc::UnboundedSender<()>,
    cancel_started: Arc<std::sync::atomic::AtomicBool>,
    done: Arc<Notify>,
    finished: Arc<std::sync::atomic::AtomicBool>,
    retire_resident: Option<Arc<std::sync::atomic::AtomicBool>>,
    resident_cancel: Option<CancellationToken>,
}

struct ChannelBackendStream {
    rx: mpsc::UnboundedReceiver<Result<BackendEvent, ProviderError>>,
}

impl Stream for ChannelBackendStream {
    type Item = Result<BackendEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// AGY 官方 CLI 订阅桥接控制器 / Official `agy` CLI bridge controller.
#[derive(Clone)]
struct AgyLaunch {args:Vec<String>,cwd:PathBuf,env:Vec<(String,String)>,version:String}
struct ProbeProcessGuard {pid:u32,kill:Box<dyn Fn(u32)+Send+Sync>,armed:bool}
impl Drop for ProbeProcessGuard {fn drop(&mut self){if self.armed{(self.kill)(self.pid);}}}
pub struct AgyBridge {
    keepalive_launches:Arc<Mutex<HashMap<String,AgyLaunch>>>,
    config: AgyBridgeConfig,
    runner: Arc<dyn AgyCommandRunner>,
    usage_probe: Arc<crate::agy_usage::UsageProbe>,
    agy_version: Mutex<Option<String>>,
    mcp_checked: Mutex<bool>,
    concurrency: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<AgySessionState>>>>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveTurnControl>>>,
    resident_sessions: Residents,
    disabled_residents: Arc<Mutex<HashSet<String>>>,
    /// 仍在运行的子进程 PID（服务退出清理与 Job Object 兜底共用）。
    /// Live child process PIDs for shutdown cleanup and the Job Object fallback.
    live_pids: Arc<Mutex<HashSet<u32>>>,
}

impl AgyBridge {
    pub fn new(config: AgyBridgeConfig) -> Self {
        Self::with_runner(config, Arc::new(SystemAgyCommandRunner))
    }

    pub fn with_runner(config: AgyBridgeConfig, runner: Arc<dyn AgyCommandRunner>) -> Self {
        let permits = config.max_concurrent_turns.max(1);
        let usage_probe=crate::agy_usage::UsageProbe::new(resolve_agy_bin(config.agy_bin.as_deref()), Arc::clone(&runner),config.usage_timeout,config.usage_cache_ttl);
        Self {
            config,
            runner,
            keepalive_launches:Default::default(),
            usage_probe,
            agy_version: Mutex::new(None),
            mcp_checked: Mutex::new(false),
            concurrency: Arc::new(Semaphore::new(permits)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            resident_sessions: Arc::new(Mutex::new(HashMap::new())),
            disabled_residents: Arc::new(Mutex::new(HashSet::new())),
            live_pids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn config(&self) -> &AgyBridgeConfig {
        &self.config
    }

    /// 记录并返回 `agy --version` / Record and return `agy --version`.
    pub fn record_version(&self) -> Result<String, ProviderError> {
        {
            let guard = self.agy_version.lock().expect("agy_version");
            if let Some(v) = guard.as_ref() {
                return Ok(v.clone());
            }
        }
        let bin = resolve_agy_bin(self.config.agy_bin.as_deref());
        let ver = self.runner.version(&bin)?;
        *self.agy_version.lock().expect("agy_version") = Some(ver.clone());
        Ok(ver)
    }

    pub fn cached_version(&self) -> Option<String> {
        self.agy_version.lock().expect("agy_version").clone()
    }

    /// 兼容旧调用：未知会话存活状态时不清理。/ Legacy call: never clean without session-liveness evidence.
    pub fn cleanup_stale_agents(&self) -> std::io::Result<usize> { Ok(0) }

    /// 仅回收已证明属于本数据库且会话已不存在的 agent。/ Reclaim only agents owned by this database whose session is gone.
    pub fn cleanup_stale_agents_for_sessions(&self, sessions: &std::collections::BTreeSet<String>) -> std::io::Result<usize> {
        match (self.config.agents_dir.as_deref(), self.config.agent_owner.as_deref()) {
            (Some(dir),Some(owner)) => cleanup_owned_harness_agents(dir,owner,sessions),
            _ => Ok(0),
        }
    }

    /// 确保 `harness` MCP 服务器已全局注册（不动其他服务器）。
    pub fn ensure_mcp_registered(&self) -> Result<bool, ProviderError> {
        if !self.config.auto_register_mcp {
            return Ok(false);
        }
        {
            let checked = self.mcp_checked.lock().expect("mcp_checked");
            if *checked {
                return Ok(false);
            }
        }
        let (Some(cfg_path), Some(script_path)) = (
            self.config.mcp_config_path.as_deref(),
            self.config.mcp_server_script.as_deref(),
        ) else {
            return Ok(false);
        };
        let bin = resolve_agy_bin(self.config.agy_bin.as_deref());
        let runner = Arc::clone(&self.runner);
        let added = ensure_harness_mcp_registered_with(cfg_path, script_path, |abs_script| {
            runner.mcp_add(&bin, abs_script)
        })?;
        *self.mcp_checked.lock().expect("mcp_checked") = true;
        Ok(added)
    }

    /// 查询 `agy --print=/usage --output-format json` 并解析双桶配额。
    pub fn query_usage(&self) -> BoxFuture<Result<AgyQuotaSnapshot, ProviderError>> {
        self.usage_probe.query()
    }

    /// 只读缓存并触发单个后台刷新，不等待 CLI / Read cache and trigger one background refresh without awaiting CLI.
    pub fn cached_usage(&self) -> crate::agy_usage::UsageSnapshot {
        self.usage_probe.snapshot()
    }

    /// 模型容量不能从 usage 猜测 / Do not infer model capacity from token usage.
    pub fn context_window(&self, model: &str) -> u64 {
        self.config.context_windows.get(model).copied().filter(|n| *n > 0)
            .unwrap_or_else(|| model_context_window(model))
    }

    /// 只读累计本地会话文件大小，不跟随链接 / Sum local conversation files read-only, without following links.
    pub fn session_data_bytes(&self, session_id: &str) -> u64 {
        let Some(id) = self.session_conversation_id(session_id) else { return 0; };
        if id.contains(['/', '\\']) || id == ".." { return 0; }
        self.config.brain_dir.as_ref().map(|root| {
            let mut bytes = conversation_data_bytes(&root.join(&id));
            // AGY 1.5.9 的原生会话在 conversations/*.db，日志在 brain / Native sessions live in conversations/*.db; logs live in brain.
            if let Some(base) = root.parent() {
                for suffix in [".db", ".db-wal", ".db-shm"] {
                    bytes = bytes.saturating_add(std::fs::metadata(base.join("conversations").join(format!("{id}{suffix}"))).map(|m| m.len()).unwrap_or(0));
                }
            }
            bytes
        }).unwrap_or(0)
    }

    pub fn session_conversation_id(&self, session_id: &str) -> Option<String> {
        let st = {
            let sessions = self.sessions.lock().expect("sessions");
            sessions.get(session_id).cloned()?
        };
        let conv_id = st.lock().expect("session_state").conversation_id.clone();
        conv_id
    }

    pub fn session_interrupted_info(&self, session_id: &str) -> (bool, Option<String>) {
        let sessions = self.sessions.lock().expect("sessions");
        let Some(st) = sessions.get(session_id) else {
            return (false, None);
        };
        let g = st.lock().expect("session_state");
        (g.was_interrupted, g.last_active_tool.clone())
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| c.cancel_started.load(std::sync::atomic::Ordering::Acquire))
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
    }

    /// 向活跃回合发送 Steer/Cancel 信号（首次尊重工具宽限期，二次立即强杀）。
    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        let ctrl = self
            .active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .cloned();
        if let Some(c) = ctrl {
            let _ = c.cancel_tx.send(());
            true
        } else {
            false
        }
    }

    /// Signal a resident step without waiting for a session settings/actor RPC.
    /// This is the same token the actor will cancel, so the two paths do not
    /// accidentally count as a second (force-kill) stop.
    pub fn cancel_resident_run_now(&self, session_id: &str, run_id: &str) -> bool {
        self.cancel_resident_run_now_with(session_id, run_id, || {})
    }

    /// Run a first-stop fence before the matching resident can finish and release queued work.
    pub fn cancel_resident_run_now_with(&self, session_id: &str, run_id: &str, before_cancel: impl FnOnce()) -> bool {
        let turns = self.active_turns.lock().expect("active_turns");
        let token = turns.get(session_id)
            .filter(|turn| turn.run_id == run_id && !turn.finished.load(std::sync::atomic::Ordering::Acquire))
            .and_then(|turn| turn.resident_cancel.as_ref());
        if let Some(token) = token {
            if !token.is_cancelled() { before_cancel(); }
            token.cancel();
        }
        token.is_some()
    }

    /// Atomically bind cancellation to the expected run, never a replacement turn.
    pub fn signal_run_cancel(&self, session_id: &str, expected_run_id: &str) -> bool {
        let tx = self
            .active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| c.run_id == expected_run_id
                && !c.finished.load(std::sync::atomic::Ordering::Acquire))
            .map(|c| c.cancel_tx.clone());
        if let Some(tx) = tx {
            tx.send(()).is_ok()
        } else {
            false
        }
    }

    /// 当前活跃回合的 run_id（无活跃回合时返回 None）。
    /// Run id of the currently active turn for this session, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
            .map(|c| c.run_id.clone())
    }

    /// 仍在运行的 AGY 子进程 PID 快照 / Snapshot of live child PIDs.
    pub fn live_child_pids(&self) -> Vec<u32> {
        self.live_pids
            .lock()
            .expect("live_pids")
            .iter()
            .copied()
            .collect()
    }

    /// 重启后按会话恢复后端 conversation 引用（服务端从持久化存储读回）。
    /// 返回 true 表示恢复值已生效；false 表示内存中已有另一个存活 conversation（内存优先）。
    /// Restore a persisted conversation ref after a restart; false means a different live ref won.
    pub fn restore_conversation(&self, session_id: &str, conversation_id: &str) -> bool {
        let conv = conversation_id.trim();
        if conv.is_empty() {
            return false;
        }
        let state = {
            let mut map = self.sessions.lock().expect("sessions");
            map.entry(session_id.to_owned())
                .or_insert_with(|| {
                    Arc::new(Mutex::new(AgySessionState {
                        session_id: session_id.to_owned(),
                        model_id: String::new(),
                        thinking: ThinkingLevel::Medium,
                        workspace_root: String::new(),
                        system_layers: Vec::new(),
                        conversation_id: None,
                        was_interrupted: false,
                        last_active_tool: None,
                        pending_steer_text: None,
                        extra_allow_rules: Vec::new(),
                    }))
                })
                .clone()
        };
        let mut g = state.lock().expect("session_state");
        match g.conversation_id.as_deref() {
            Some(existing) if existing != conv => false,
            Some(_) => true,
            None => {
                g.conversation_id = Some(conv.to_owned());
                true
            }
        }
    }

    /// 服务退出时关闭全部 AGY 回合与子进程：先取消，等待（有超时），再强杀残留进程树。
    /// Close every AGY turn and child process on service exit, bounded by `timeout`.
    pub async fn shutdown(&self, timeout: Duration) -> usize {
        self.usage_probe.shutdown().await;
        let ctrls: Vec<ActiveTurnControl> = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns.values().cloned().collect()
        };
        // 连发两次取消：第二次绕过工具宽限期立即强杀。
        for c in &ctrls {
            c.cancel_started
                .store(true, std::sync::atomic::Ordering::Release);
            let _ = c.cancel_tx.send(());
            let _ = c.cancel_tx.send(());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline
            && ctrls
                .iter()
                .any(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resident_sids: Vec<String> = self
            .resident_sessions
            .lock()
            .expect("resident_sessions")
            .keys()
            .cloned()
            .collect();
        let mut killed_residents = 0usize;
        for sid in &resident_sids {
            if self.close_resident_session(sid) {
                killed_residents += 1;
            }
        }
        let remaining = self.live_child_pids();
        for pid in &remaining {
            kill_process_tree(*pid);
        }
        let sids: Vec<String> = self
            .sessions
            .lock()
            .expect("sessions")
            .keys()
            .cloned()
            .collect();
        for sid in &sids {
            self.close_session(sid);
        }
        remaining.len() + killed_residents
    }

    /// 该会话当前是否持有存活的后台常驻交互进程。
    pub fn has_resident_process(&self, session_id: &str) -> bool {
        self.resident_sessions
            .lock()
            .expect("resident_sessions")
            .contains_key(session_id)
    }

    /// 仅关闭指定会话的常驻交互进程（保留会话记忆与 `conversation_id`，供切回 `-p` 模式使用）。
    pub fn close_resident_session(&self, session_id: &str) -> bool {
        kill_and_remove_resident(&self.resident_sessions, session_id)
    }

    /// Replace an idle resident with a shared prewarm slot after model commit.
    pub fn prewarm_resident_model(&self, session_id: &str, model: &str) {
        let turns = self.active_turns.lock().expect("active_turns");
        if turns.contains_key(session_id) { return; }
        resident_stream::prewarm_model(&self.config, &self.runner, &self.resident_sessions, session_id, model);
    }

    /// Apply the committed setting and retire the current resident without cancelling its turn.
    pub fn set_resident_enabled(&self, session_id: &str, enabled: bool) {
        let turns = self.active_turns.lock().expect("active_turns");
        let mut disabled = self.disabled_residents.lock().expect("disabled_residents");
        if enabled {
            disabled.remove(session_id);
            return;
        }
        disabled.insert(session_id.to_owned());
        if let Some(retire) = turns.get(session_id).and_then(|turn| turn.retire_resident.as_ref()) {
            retire.store(true, std::sync::atomic::Ordering::Release);
        } else {
            self.close_resident_session(session_id);
        }
    }

    /// 关闭或换窗时删除专用 `agent.md` 目录并清理内存状态与常驻进程。
    pub fn close_session(&self, session_id: &str) {
        self.signal_session_cancel(session_id);
        self.close_resident_session(session_id);
        self.disabled_residents.lock().expect("disabled_residents").remove(session_id);
        self.sessions.lock().expect("sessions").remove(session_id);
        self.keepalive_launches.lock().expect("keepalive launches").remove(session_id);
        if let Some(dir) = self.config.agents_dir.as_deref() {
            let _ = remove_session_agent(dir, session_id);
        }
    }

    fn ensure_session_state(
        &self,
        session_id: &str,
        model_id: &str,
        workspace_root: &str,
        system_layers: &[String],
    ) -> Arc<Mutex<AgySessionState>> {
        let mut map = self.sessions.lock().expect("sessions");
        let entry = map
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(AgySessionState {
                    session_id: session_id.to_owned(),
                    model_id: model_id.to_owned(),
                    thinking: ThinkingLevel::Medium,
                    workspace_root: workspace_root.to_owned(),
                    system_layers: system_layers.to_vec(),
                    conversation_id: None,
                    was_interrupted: false,
                    last_active_tool: None,
                    pending_steer_text: None,
                    extra_allow_rules: Vec::new(),
                }))
            })
            .clone();
        {
            let mut g = entry.lock().expect("session_state");
            if !model_id.is_empty() {
                g.model_id = model_id.to_owned();
            }
            if !workspace_root.is_empty() {
                g.workspace_root = workspace_root.to_owned();
            }
            if !system_layers.is_empty() {
                g.system_layers = system_layers.to_vec();
            }
        }
        entry
    }

    /// Replay an isolated local SQLite fork with the SAME agent/model/system/MCP options.
    /// The caller serializes this with real turns. Only the disposable bridge sees the fork ID.
    pub fn cache_keepalive(&self, session_id:String, model:String, _cwd:String, _system:Vec<String>, _mcp:Option<AgyMcpSessionEnv>, cancel:CancellationToken)->BoxFuture<Result<(Option<TokenUsage>,Option<bool>),ProviderError>> {
        let conv=self.session_conversation_id(&session_id);let config=self.config.clone();let runner=self.runner.clone();
        let launch=self.keepalive_launches.lock().expect("keepalive launches").get(&session_id).cloned();
        Box::pin(async move {
            let mut launch=launch.ok_or_else(||ProviderError::Protocol{message:"AGY exact launch baseline missing".into()})?;
            let root=config.brain_dir.as_ref().and_then(|r|r.parent()).ok_or_else(||ProviderError::Protocol{message:"AGY storage unavailable".into()})?.join("conversations");
            let conv=conv.ok_or_else(||ProviderError::Protocol{message:"AGY no conversation baseline".into()})?;
            let fork=crate::agy_fork::Fork::create(&root,&conv)?;
            if let Some(i)=launch.args.iter().position(|a|a=="--conversation") {launch.args[i+1]=fork.id.clone();}else{launch.args.extend(["--conversation".into(),fork.id.clone()]);}
            // The original agent file, settings, MCP environment and model are untouched.
            let bin=resolve_agy_bin(config.agy_bin.as_deref());let args=launch.args;let cwd=launch.cwd;let env=launch.env;
            let input=encode_stdin_user_message("[缓存保活] 只回复 OK");
            let (tx,rx)=tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move||{let r=runner.spawn_turn(&bin,&args,&cwd,&input,&env);if let Err(Ok(p))=tx.send(r){(p.kill_fn)(p.pid);}});
            let mut process=tokio::time::timeout(Duration::from_secs(10),rx).await.map_err(|_|ProviderError::Protocol{message:"AGY fork spawn deadline".into()})?.map_err(|e|ProviderError::Protocol{message:e.to_string()})??;
            let mut guard=ProbeProcessGuard{pid:process.pid,kill:process.kill_fn,armed:true};
            let mut parser=AgyStreamParser::new(model,launch.version,config.brain_dir.clone());parser.conversation_id=Some(fork.id.clone());
            let deadline=tokio::time::sleep(Duration::from_secs(55));tokio::pin!(deadline);let mut usage=None;let mut error=None;let mut cache_metric_reported=false;
            loop {tokio::select!{line=process.stdout_lines.recv()=>match line{Some(line)=>{if let Ok(raw)=serde_json::from_str::<Value>(&line){cache_metric_reported|=raw.pointer("/result/usage/cache_read_tokens").and_then(Value::as_u64).is_some();}for e in parser.feed_line(&line){match e{Ok(BackendEvent::Model(ModelEvent::Usage{usage:u}))=>usage=Some(u),Err(e)=>error=Some(e),_=>{}}}},None=>break},_=&mut deadline=>{error=Some(ProviderError::Protocol{message:"AGY fork deadline exceeded".into()});(guard.kill)(guard.pid);break;},_=cancel.cancelled()=>{error=Some(ProviderError::Cancelled);(guard.kill)(guard.pid);break;}}}
            let exit=tokio::task::spawn_blocking(move||{let code=process.wait_handle.join().ok().flatten();let stderr=process.stderr_handle.join().unwrap_or_default();(code,stderr)}).await.map_err(|e|ProviderError::Protocol{message:e.to_string()})?;
            guard.armed=false;
            for e in parser.finish_on_exit(exit.0, error.is_some(), &exit.1) {if let Err(e)=e{error=Some(e);}}
            fork.verify()?;fork.cleanup()?;
            if let Some(e)=error{return Err(ProviderError::Protocol{message:format!("{e}; source_hash_unchanged=true; fork_removed=true")});}
            let hit=usage.as_ref().and_then(|u|if u.cache_read_tokens>0 || cache_metric_reported {Some(u.cache_read_tokens>0)}else{None});Ok((usage,hit))
        })
    }

    /// 启动单个 AGY 回合（默认关闭常驻模式，走单次 `-p` 路径）。
    #[allow(clippy::too_many_arguments)]
    pub fn run_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            AgyTurnOptions {
                mcp_env,
                resident: false,
            },
            cancel,
        )
    }

    /// 启动单个 AGY 回合（支持 `AgyTurnOptions::resident` 后台常驻交互模式及异常自动回退 `-p` 模式）。
    #[allow(clippy::too_many_arguments)]
    pub fn run_turn_with_options(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: AgyTurnOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_inner(session_id, run_id, model_id, workspace_root, system_layers,
                            user_prompt, options, cancel, false)
    }

    /// Run a direct subagent turn with explicitly scoped per-step and turn-total usage.
    #[allow(clippy::too_many_arguments)]
    pub fn run_subagent_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_inner(session_id, run_id, model_id, workspace_root, system_layers,
                            user_prompt, AgyTurnOptions { mcp_env, resident: false }, cancel, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_turn_inner(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: AgyTurnOptions,
        cancel: CancellationToken,
        scoped_usage: bool,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let AgyTurnOptions { mcp_env, resident } = options;
        let session_id = session_id.into();
        let run_id = run_id.into();
        let model_id = model_id.into();
        let workspace_root = workspace_root.into();
        let user_prompt = user_prompt.into();
        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let concurrency = Arc::clone(&self.concurrency);
        let active_turns = Arc::clone(&self.active_turns);
        let resident_sessions = Arc::clone(&self.resident_sessions);
        let disabled_residents = Arc::clone(&self.disabled_residents);
        let live_pids = Arc::clone(&self.live_pids);
        let keepalive_launches=Arc::clone(&self.keepalive_launches);
        let usage_probe = Arc::clone(&self.usage_probe);

        let agy_version = self.cached_version();
        let mcp_checked = *self.mcp_checked.lock().expect("mcp_checked");
        let session_state = self.ensure_session_state(
            &session_id,
            &model_id,
            &workspace_root,
            &system_layers,
        );

        Box::pin(async move {
            let setup_runner=Arc::clone(&runner);let setup_config=config.clone();
            let setup=tokio::task::spawn_blocking(move || {
                let bin=resolve_agy_bin(setup_config.agy_bin.as_deref());
                let version=agy_version.map(Ok).unwrap_or_else(||setup_runner.version(&bin))?;
                if setup_config.auto_register_mcp && !mcp_checked {
                    if let (Some(cfg),Some(script))=(setup_config.mcp_config_path.as_deref(),setup_config.mcp_server_script.as_deref()) {
                        ensure_harness_mcp_registered_with(cfg,script,|abs|setup_runner.mcp_add(&bin,abs))?;
                    }
                }
                Ok::<_,ProviderError>(version)
            });
            let agy_version=tokio::select! {
                _=cancel.cancelled()=>return Err(ProviderError::Cancelled),
                result=tokio::time::timeout(config.startup_timeout,setup)=>result
                    .map_err(|_|ProviderError::Transport{message:"AGY_TIMEOUT: initialization deadline exceeded，可重试".into(),retryable:true})?
                    .map_err(|e|ProviderError::Transport{message:e.to_string(),retryable:true})??,
            };
            if model_id.trim().is_empty() {
                return Err(ProviderError::Protocol {
                    message: "agy-bridge requires explicit model_id".to_owned(),
                });
            }

            let prev_turn = {
                active_turns
                    .lock()
                    .expect("active_turns")
                    .get(&session_id)
                    .cloned()
            };
            if let Some(prev) = prev_turn {
                let notified = prev.done.notified();
                tokio::pin!(notified);
                // Register waiter BEFORE checking `finished` to avoid tokio::sync::Notify lost wakeup.
                notified.as_mut().enable();
                if !prev.finished.load(std::sync::atomic::Ordering::Acquire) {
                    if !prev.cancel_started.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        let _ = prev.cancel_tx.send(());
                    }
                    if !prev.finished.load(std::sync::atomic::Ordering::Acquire) {
                        tokio::select! {
                            _ = notified => {}
                            _ = tokio::time::sleep(config.tool_grace_period + Duration::from_secs(2)) => {}
                        }
                    }
                }
            }

            let permit = tokio::select! {
                _=cancel.cancelled()=>return Err(ProviderError::Cancelled),
                result=tokio::time::timeout(config.startup_timeout,concurrency.acquire_owned())=>result
                    .map_err(|_|ProviderError::Transport{message:"AGY_TIMEOUT: concurrency wait deadline exceeded，可重试".into(),retryable:true})?
                    .map_err(|_|ProviderError::Protocol{message:"agy concurrency semaphore closed".into()})?,
            };

            let agent_name = agent_name_for_session(&session_id);
            let default_tools;
            let tools = if let Some(mcp) = &mcp_env {
                mcp.tool_definitions.as_ref()
            } else {
                default_tools = default_harness_tools();
                &default_tools
            };
            if let Some(agents_dir) = config.agents_dir.as_deref() {
                let md = build_agent_markdown_with_tools(&agent_name, &system_layers, &workspace_root, tools);
                write_owned_session_agent(agents_dir, &session_id, &md, config.agent_owner.as_deref())?;
            }

            let (conv_id, effective_prompt, allow_rules) = {
                let mut g = session_state.lock().expect("session_state");
                let steer = g.pending_steer_text.take().filter(|s| !s.trim().is_empty());
                let combined_prompt = match steer {
                    Some(steer_txt) if !user_prompt.contains(&steer_txt) => {
                        if user_prompt.trim().is_empty() {
                            steer_txt
                        } else {
                            format!("[Steer]: {steer_txt}\n\n{user_prompt}")
                        }
                    }
                    _ => user_prompt.clone(),
                };
                let prompt = if g.was_interrupted {
                    g.was_interrupted = false;
                    let tool = g.last_active_tool.take();
                    format_interrupted_resume_prefix(tool.as_deref(), &combined_prompt)
                } else {
                    combined_prompt
                };
                let mut rules = config.extra_allow_rules.clone();
                for r in &g.extra_allow_rules {
                    if !rules.contains(r) {
                        rules.push(r.clone());
                    }
                }
                (g.conversation_id.clone(), prompt, rules)
            };
            let settings_json = build_turn_settings_with_tools(tools, &allow_rules);
            let stdin_payload = encode_stdin_user_message(&effective_prompt);

            let mut env_vars = Vec::new();
            let turn_tool_cancel = CancellationToken::new();
            if let Some(ref mcp) = mcp_env {
                env_vars.push(("HARNESS_MCP_ENDPOINT".to_owned(), mcp.endpoint.clone()));
                env_vars.push(("HARNESS_MCP_TOKEN".to_owned(), mcp.token.clone()));
                if let Some(id) = &mcp.catalog_id {
                    env_vars.push(("HARNESS_MCP_CATALOG".to_owned(), id.clone()));
                }

                if let Some(ref cb) = mcp.on_turn_tool_cancel {
                    cb(turn_tool_cancel.clone());
                }
            }

            let (ev_tx, ev_rx) = mpsc::unbounded_channel();
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            let cancel_started_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let finished_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let retire_resident = {
                let mut turns = active_turns.lock().expect("active_turns");
                let enabled = resident && !disabled_residents.lock().expect("disabled_residents").contains(&session_id);
                let retire = enabled.then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
                turns.insert(
                    session_id.clone(),
                    ActiveTurnControl {
                        run_id: run_id.clone(),
                        cancel_tx,
                        cancel_started: Arc::clone(&cancel_started_flag),
                        done: Arc::clone(&done_notify),
                        finished: Arc::clone(&finished_flag),
                        resident_cancel: retire.as_ref().map(|_| cancel.clone()),
                        retire_resident: retire.clone(),
                    },
                );
                retire
            };

            let bin = resolve_agy_bin(config.agy_bin.as_deref());
            let cwd = PathBuf::from(&workspace_root);

            tokio::spawn(async move {
                let _permit = permit;
                let mut attempt = 0usize;
                let mut current_conv = conv_id;
                let mut turn_deadline=tokio::time::Instant::now()+config.turn_timeout;
                let activity = mcp_env.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();
                let idle_timeout = config.turn_timeout.min(config.idle_timeout);

                let mut run_print_loop = true;
                if retire_resident.is_some() {
                    if let Ok(baseline_args) = build_turn_argv(
                        &model_id,
                        &agent_name,
                        current_conv.as_deref(),
                        &settings_json,
                    ) {
                        keepalive_launches.lock().expect("keepalive launches").insert(
                            session_id.clone(),
                            AgyLaunch {
                                args: baseline_args,
                                cwd: cwd.clone(),
                                env: env_vars.clone(),
                                version: agy_version.clone(),
                            },
                        );
                    }
                    let outcome = run_resident_turn_attempt(
                        &config,
                        &runner,
                        &resident_sessions,
                        &session_state,
                        &session_id,
                        &model_id,
                        &agent_name,
                        &agy_version,
                        &cwd,
                        &settings_json,
                        &env_vars,
                        &mcp_env,
                        &effective_prompt,
                        current_conv.clone(),
                        &turn_tool_cancel,
                        &cancel,
                        &mut cancel_rx,
                        &cancel_started_flag,
                        retire_resident.as_deref().expect("resident control"),
                        &ev_tx,
                    )
                    .await;
                    match outcome {
                        ResidentTurnOutcome::Completed | ResidentTurnOutcome::Cancelled => {
                            run_print_loop = false;
                        }
                        ResidentTurnOutcome::RateLimited {
                            message,
                            conv_id: rl_conv,
                            had_side_effects,
                            last_tool,
                        } => {
                            emit_resident_rate_limited(
                                &model_id,
                                message,
                                rl_conv,
                                had_side_effects,
                                last_tool,
                                &usage_probe,
                                &session_state,
                                &ev_tx,
                            )
                            .await;
                            run_print_loop = false;
                        }
                        ResidentTurnOutcome::FallbackToPrint(reason) => {
                            warn_resident_fallback(&reason, &session_id, &ev_tx);
                            turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                        }
                        ResidentTurnOutcome::FailedAfterDispatch(reason) => {
                            let _ = ev_tx.send(Err(ProviderError::Transport {
                                message: format!("AGY_RESIDENT_NOT_REPLAYED: 常驻回合投递后失败或投递状态不明，未重发（{reason}）"),
                                retryable: false,
                            }));
                            run_print_loop = false;
                        }
                    }
                } else {
                    kill_and_remove_resident(&resident_sessions, &session_id);
                }

                while run_print_loop {
                    let args = match build_turn_argv(
                        &model_id,
                        &agent_name,
                        current_conv.as_deref(),
                        &settings_json,
                    ) {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = ev_tx.send(Err(e));
                            break;
                        }
                    };

                    keepalive_launches.lock().expect("keepalive launches").insert(session_id.clone(),AgyLaunch{args:args.clone(),cwd:cwd.clone(),env:env_vars.clone(),version:agy_version.clone()});
                    let mut parser = AgyStreamParser::new(model_id.clone(),agy_version.clone(),config.brain_dir.clone());
                    parser.conversation_id=current_conv.clone();
                    parser.scoped_usage = scoped_usage;
                    // Resumed transcripts contain earlier turns: never replay their thinking as new output.
                    let _=parser.poll_thinking();
                    let host_generation = activity.generation();
                    let (spawn_tx,spawn_rx)=tokio::sync::oneshot::channel();
                    let spawn_runner=Arc::clone(&runner);let spawn_bin=bin.clone();let spawn_cwd=cwd.clone();
                    let spawn_payload=stdin_payload.clone();let spawn_env=env_vars.clone();
                    tokio::task::spawn_blocking(move || {
                        let result=spawn_runner.spawn_turn(&spawn_bin,&args,&spawn_cwd,&spawn_payload,&spawn_env);
                        // A late child must not outlive the timed-out request that owned it.
                        if let Err(Ok(child))=spawn_tx.send(result) {(child.kill_fn)(child.pid);}
                    });
                    let spawned=tokio::select! {
                        _=cancel.cancelled()=>{let _=ev_tx.send(Err(ProviderError::Cancelled));break;},
                        result=tokio::time::timeout(config.startup_timeout,spawn_rx)=>match result {
                            Ok(Ok(Ok(child)))=>child,
                            Ok(Ok(Err(error)))=>{let _=ev_tx.send(Err(error));break;},
                            _=>{let _=ev_tx.send(Err(ProviderError::Transport{message:"AGY_TIMEOUT: spawn deadline exceeded，可重试".into(),retryable:true}));break;},
                        }
                    };

                    let SpawnedAgyTurn {
                        pid,
                        mut stdout_lines,
                        stderr_handle,
                        wait_handle,
                        kill_fn,
                    } = spawned;

                    live_pids.lock().expect("live_pids").insert(pid);

                    let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel();
                    std::thread::spawn(move || {
                        let code = wait_handle.join().ok().flatten();
                        let stderr = stderr_handle.join().unwrap_or_default();
                        let _ = exit_tx.send((code, stderr));
                    });

                    let mut we_killed = false;
                    let mut grace_deadline: Option<Pin<Box<tokio::time::Sleep>>> = None;
                    let mut cancel_signal_count = 0usize;
                    let mut exit_info: Option<(Option<i32>, String)> = None;
                    let mut pending_rate_limit: Option<String> = None;
                    let mut stdout_closed = false;
                    let mut idle_deadline=tokio::time::Instant::now()+config.idle_timeout;
                    let mut timed_out=false;
                    let mut reap_deadline=None;
                    let mut thinking_poll=tokio::time::interval(Duration::from_millis(250));
                    loop {
                        tokio::select! {
                            _=thinking_poll.tick(), if !timed_out => {
                                for item in parser.poll_thinking() {let _=ev_tx.send(item);}
                            }
                            _ = activity.idle_until(turn_deadline.min(idle_deadline), idle_timeout),
                                if !timed_out && !we_killed && cancel_signal_count == 0 => {
                                timed_out=true;we_killed=true;turn_tool_cancel.cancel();kill_fn(pid);
                                reap_deadline=Some(tokio::time::Instant::now()+Duration::from_secs(2));
                                let _=ev_tx.send(Err(ProviderError::Transport{message:"AGY_TIMEOUT: no output or turn deadline exceeded，回合失败，可重试".into(),retryable:true}));
                            }
                            _=async {if let Some(deadline)=reap_deadline {tokio::time::sleep_until(deadline).await;}}, if reap_deadline.is_some()=>break,
                            maybe_line = stdout_lines.recv(), if !stdout_closed => {
                                match maybe_line {
                                    Some(line) => {
                                        // Only child output is activity, not the local thinking poll.
                                        if !timed_out && !we_killed && cancel_signal_count == 0 {
                                            let activity = tokio::time::Instant::now();
                                            turn_deadline = activity + config.turn_timeout;
                                            idle_deadline = activity + config.idle_timeout;
                                        }
                                        let was_tool_active = parser.active_tool.is_some();
                                        let events = parser.feed_line(&line);
                                        if let Some(ref cid) = parser.conversation_id {
                                            current_conv = Some(cid.clone());
                                            session_state.lock().expect("session_state").conversation_id = Some(cid.clone());
                                        }
                                        if grace_deadline.is_some() && was_tool_active && parser.active_tool.is_none() && !we_killed {
                                            we_killed = true;
                                            turn_tool_cancel.cancel();
                                            if let Some(ref mcp) = mcp_env {
                                                if let Some(ref tc) = mcp.tool_cancel {
                                                    tc.cancel();
                                                }
                                            }
                                            kill_fn(pid);
                                            reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                        }
                                        if parser.emitted_finished {
                                            pending_rate_limit = None;
                                            parser.rate_limited_message = None;
                                            for item in events {
                                                let _ = ev_tx.send(item);
                                            }
                                        } else if let Some(rl) = parser.rate_limited_message.take() {
                                            pending_rate_limit = Some(rl);
                                        } else {
                                            for item in events {
                                                let _ = ev_tx.send(item);
                                            }
                                        }
                                    }
                                    None => {
                                        stdout_closed = true;
                                        if exit_info.is_some() {
                                            break;
                                        }
                                    }
                                }
                            }
                            res = &mut exit_rx, if exit_info.is_none() => {
                                exit_info = Some(res.unwrap_or((None, String::new())));
                                if stdout_closed {
                                    break;
                                }
                            }
                            _ = cancel.cancelled(), if cancel_signal_count == 0 => {
                                cancel_signal_count = 1;
                                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                                if parser.active_tool.is_none() {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_fn(pid);
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                } else {
                                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                                }
                            }
                            Some(()) = cancel_rx.recv() => {
                                cancel_signal_count += 1;
                                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                                if cancel_signal_count >= 2 || parser.active_tool.is_none() {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_fn(pid);
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                } else if grace_deadline.is_none() {
                                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                                }
                            }
                            _ = async {
                                if let Some(ref mut g) = grace_deadline {
                                    g.as_mut().await;
                                }
                            }, if grace_deadline.is_some() => {
                                grace_deadline = None;
                                if !we_killed {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_fn(pid);
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                }
                            }
                        }
                    }

                    if timed_out { live_pids.lock().expect("live_pids").remove(&pid); break; }
                    while let Ok(line) = stdout_lines.try_recv() {
                        let events = parser.feed_line(&line);
                        if let Some(ref cid) = parser.conversation_id {
                            current_conv = Some(cid.clone());
                            session_state
                                .lock()
                                .expect("session_state")
                                .conversation_id = Some(cid.clone());
                        }
                        if parser.emitted_finished {
                            pending_rate_limit = None;
                            parser.rate_limited_message = None;
                            for item in events {
                                let _ = ev_tx.send(item);
                            }
                        } else if let Some(rl) = parser.rate_limited_message.take() {
                            pending_rate_limit = Some(rl);
                        } else {
                            for item in events {
                                let _ = ev_tx.send(item);
                            }
                        }
                    }

                    live_pids.lock().expect("live_pids").remove(&pid);
                    let (exit_code, stderr) = exit_info.unwrap_or((None, String::new()));
                    if we_killed && !parser.saw_result {
                        let mut g = session_state.lock().expect("session_state");
                        g.was_interrupted = true;
                        g.last_active_tool =
                            parser.active_tool.clone().or(parser.last_active_tool.clone());
                    }

                    let tail_events = parser.finish_on_exit(exit_code, we_killed, &stderr);
                    if parser.emitted_finished {
                        pending_rate_limit = None;
                        parser.rate_limited_message = None;
                    } else if let Some(rl) = parser.rate_limited_message.take() {
                        pending_rate_limit = Some(rl);
                    }

                    if let Some(rl_msg) = (!parser.emitted_finished).then_some(pending_rate_limit).flatten() {
                        let bucket_id = bucket_for_model(&model_id);
                        let snap = usage_probe.query().await.ok();

                        let (exhausted, reset_time) = match &snap {
                            Some(s) => {
                                let b = s.bucket_for_model(&model_id);
                                (b.is_exhausted(), b.earliest_reset_time().map(str::to_owned))
                            }
                            None => (false, None),
                        };

                        // 本回合已有工具步骤进入 ACTIVE/DONE，说明副作用已经发生：
                        // 原样重放 stdin_payload 会再次提交原始任务并重复执行非幂等命令。
                        // 此时不自动重试，改为标记 Interrupted，由下一回合的续接前缀恢复。
                        // Side effects already happened, so never replay the same payload;
                        // mark the turn interrupted and let the resume prefix continue it.
                        let had_side_effects = parser.had_tool_step || activity.generation() != host_generation;
                        if !exhausted
                            && !had_side_effects
                            && attempt < config.rate_limit_max_retries
                            && !we_killed
                            && !cancel.is_cancelled()
                        {
                            let shift = attempt.min(6) as u32;
                            let delay = config.rate_limit_initial_backoff.saturating_mul(1 << shift);
                            attempt += 1;
                            tokio::select! {
                                _ = tokio::time::sleep(delay) => continue,
                                _ = cancel.cancelled() => {
                                    if let Some(usage) = parser.rate_limited_summary.take() {
                                        let _ = ev_tx.send(Ok(parser.usage_event(usage, true)));
                                    }
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                    break;
                                }
                            }
                        }

                        let continuation_hint = if had_side_effects && !we_killed {
                            let mut g = session_state.lock().expect("session_state");
                            g.was_interrupted = true;
                            g.last_active_tool =
                                parser.last_active_tool.clone().or(parser.active_tool.clone());
                            let tool = g.last_active_tool.clone().unwrap_or_else(|| "无".to_owned());
                            format!(
                                "；本回合已执行工具步骤（最后活跃工具 {tool}），未自动重放原任务，下一回合将按「上一回合被中断」续接"
                            )
                        } else {
                            String::new()
                        };

                        if let Some(usage) = parser.rate_limited_summary.take() {
                            let _ = ev_tx.send(Ok(parser.usage_event(usage, true)));
                        }
                        let _ = ev_tx.send(Err(ProviderError::RateLimited {
                            message: format!(
                                "RESOURCE_EXHAUSTED for {} (reset_time={:?}): {}{continuation_hint}",
                                bucket_id.as_str(),
                                reset_time,
                                rl_msg
                            ),
                            retry_after_ms: None,
                        }));
                        break;
                    }

                    for item in tail_events {
                        let _ = ev_tx.send(item);
                    }
                    break;
                }

                let mut turns = active_turns.lock().expect("active_turns");
                if turns.get(&session_id).is_some_and(|c| c.run_id == run_id) {
                    if retire_resident.as_ref().is_some_and(|retire| retire.load(std::sync::atomic::Ordering::Acquire)) {
                        kill_and_remove_resident(&resident_sessions, &session_id);
                    }
                    turns.remove(&session_id);
                }
                finished_flag.store(true, std::sync::atomic::Ordering::Release);
                done_notify.notify_waiters();
            });

            Ok(Box::pin(ChannelBackendStream { rx: ev_rx }) as BackendStream)
        })
    }
}

impl SessionBackendFactory for AgyBridge {
    fn open(&self, spec: OpenSession) -> BoxFuture<Result<OpenedBackend, ProviderError>> {
        let sid = spec.session_id.as_str().to_owned();
        let ver_res = self.record_version();
        let reg_res = self.ensure_mcp_registered();
        let state = self.ensure_session_state(
            &sid,
            &spec.model_id,
            &spec.workspace_root,
            &spec.system_layers,
        );
        {
            let mut g = state.lock().expect("session_state");
            g.thinking = spec.thinking;
            if let Some(ref cp) = spec.resume_checkpoint_ref {
                g.conversation_id = Some(cp.clone());
            }
        }
        let agent_write_res = self.config.agents_dir.as_deref().map(|dir| {
            let md = build_agent_markdown(
                &agent_name_for_session(&sid),
                &spec.system_layers,
                &spec.workspace_root,
            );
            write_owned_session_agent(dir, &sid, &md, self.config.agent_owner.as_deref())
        });

        Box::pin(async move {
            let _ = ver_res?;
            let _ = reg_res?;
            if let Some(res) = agent_write_res {
                res?;
            }
            Ok(OpenedBackend {
                session_id: spec.session_id,
                provider_id: spec.provider_id,
                capabilities: RequestCapabilities::agy_cli(),
                backend_session_ref: spec.resume_checkpoint_ref,
            })
        })
    }
}

impl BackendControl for AgyBridge {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>> {
        match cmd {
            BackendCommand::CancelStep { run_id, .. } => {
                let matched_sid = {
                    let turns = self.active_turns.lock().expect("active_turns");
                    turns
                        .iter()
                        .find(|(_, c)| c.run_id == run_id.as_str())
                        .map(|(sid, c)| (sid.clone(), c.cancel_tx.clone()))
                };
                if let Some((sid, tx)) = matched_sid {
                    let _ = tx.send(());
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: true,
                            ack_ref: Some(sid),
                            detail: Some("cancel signaled".to_owned()),
                        })
                    })
                } else {
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: false,
                            ack_ref: None,
                            detail: Some("no active turn for run_id".to_owned()),
                        })
                    })
                }
            }
            BackendCommand::Steer { run_id, text } => {
                let matched_sid = {
                    let turns = self.active_turns.lock().expect("active_turns");
                    turns
                        .iter()
                        .find(|(_, c)| c.run_id == run_id.as_str())
                        .map(|(sid, c)| (sid.clone(), c.cancel_tx.clone()))
                };
                if let Some((sid, tx)) = matched_sid {
                    let trimmed = text.trim();
                    let has_steer_text = !trimmed.is_empty();
                    if has_steer_text {
                        if let Some(state) = self.sessions.lock().expect("sessions").get(&sid).cloned() {
                            let mut g = state.lock().expect("session_state");
                            match &mut g.pending_steer_text {
                                Some(existing) => {
                                    existing.push_str("\n\n");
                                    existing.push_str(trimmed);
                                }
                                slot @ None => *slot = Some(trimmed.to_owned()),
                            }
                        }
                    }
                    let _ = tx.send(());
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: true,
                            ack_ref: Some(sid),
                            detail: Some(if has_steer_text {
                                "steer interrupt signaled; steer text queued for next turn".to_owned()
                            } else {
                                "steer interrupt signaled".to_owned()
                            }),
                        })
                    })
                } else {
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: false,
                            ack_ref: None,
                            detail: Some("no active turn to steer".to_owned()),
                        })
                    })
                }
            }
            BackendCommand::RewindTo { .. } => Box::pin(async move {
                Err(ProviderError::CapabilityUnsupported {
                    capability: "rewind_to".to_owned(),
                })
            }),
            BackendCommand::UpdateThinking { thinking } => {
                let sessions = self.sessions.lock().expect("sessions");
                for st in sessions.values() {
                    st.lock().expect("session_state").thinking = thinking;
                }
                Box::pin(async move {
                    Ok(BackendAck {
                        accepted: true,
                        ack_ref: None,
                        detail: None,
                    })
                })
            }
            BackendCommand::Shutdown => {
                let sids: Vec<String> = self
                    .sessions
                    .lock()
                    .expect("sessions")
                    .keys()
                    .cloned()
                    .collect();
                for sid in &sids {
                    self.close_session(sid);
                }
                Box::pin(async move {
                    Ok(BackendAck {
                        accepted: true,
                        ack_ref: None,
                        detail: Some(format!("closed {} session(s)", sids.len())),
                    })
                })
            }
        }
    }
}
