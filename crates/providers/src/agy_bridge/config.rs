use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{ProviderError, ProviderId, QuotaBucketId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::resident::{
    default_agy_settings_path, default_pty_script, DEFAULT_ESC_INTERRUPT_TIMEOUT,
    DEFAULT_INTERACTIVE_ERROR_STALL_TIMEOUT, DEFAULT_INTERACTIVE_QUIET_PERIOD, DEFAULT_MODEL_SWITCH_TIMEOUT,
    DEFAULT_RESUME_READY_TIMEOUT, DEFAULT_TRANSCRIPT_POLL_INTERVAL, DEFAULT_TRANSCRIPT_STALL_TIMEOUT,
};
use crate::resolve_quota_bucket;
/// 默认并发回合上限 / Default max concurrent agy turn processes.
pub const DEFAULT_AGY_MAX_CONCURRENT_TURNS: usize = 16;
/// 工具步活跃时 Steer/Cancel 的默认宽限期 / Default grace period while a tool step is ACTIVE.
pub const DEFAULT_TOOL_GRACE_PERIOD: Duration = Duration::from_secs(10);
/// 暴露给 agy 的 harness MCP 服务器名 / Registered MCP server name for harness.
pub const HARNESS_MCP_SERVER_NAME: &str = "harness";
/// 退出码 0 缺失结构时附带的原始输出最大样本字节数 / Max raw stdout sample bytes for SCHEMA_DRIFT.
pub(super) const SCHEMA_DRIFT_SAMPLE_MAX_BYTES: usize = 2048;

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
            // 每次探测约 200 MB；保活只认 5 分钟内的样本，留出刷新时间 / A probe takes about 200 MB; cache keepalive trusts samples of up to 5 minutes, so leave time to refresh.
            usage_cache_ttl: Duration::from_secs(180),
            startup_timeout: crate::process_job::START_LIMIT,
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
        if visited > 4096 {
            return 20 * 1024 * 1024;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
        } else if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                pending.push(entry.path());
            }
        }
        if bytes >= 20 * 1024 * 1024 {
            break;
        }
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

/// `agy usage --json` 单个时间窗配额 / Single quota window from `agy usage --json`.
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
    fn windows(&self) -> impl Iterator<Item = &QuotaWindow> {
        [&self.five_hour, &self.weekly].into_iter().flatten()
    }

    pub fn is_exhausted(&self) -> bool {
        self.windows().any(|window| window.remaining_fraction <= 0.0)
    }

    /// When the account works again: every exhausted window has to reset first. With quota left, the next reset.
    pub fn usable_again_at(&self) -> Option<&str> {
        self.windows()
            .filter(|window| window.remaining_fraction <= 0.0)
            .max_by_key(|window| chrono::DateTime::parse_from_rfc3339(&window.reset_time).ok())
            .or_else(|| self.windows().next())
            .map(|window| window.reset_time.as_str())
    }
}

/// `agy usage --json` 完整快照 / Parsed AGY dual-bucket usage snapshot.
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

pub fn default_agents_dir() -> Option<PathBuf> {
    harness_process::user_home().map(|h| h.join(".gemini").join("config").join("agents"))
}

pub fn default_brain_dir() -> Option<PathBuf> {
    harness_process::user_home().map(|h| h.join(".gemini").join("antigravity-cli").join("brain"))
}

pub fn default_mcp_config_path() -> Option<PathBuf> {
    harness_process::user_home().map(|h| h.join(".gemini").join("config").join("mcp_config.json"))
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

/// 在 Windows `%LOCALAPPDATA%` 及其 MSIX 沙盒 `LocalCache` 中定位最新修改的 `agy.exe`。
/// Locate the newest `agy.exe` under `%LOCALAPPDATA%\agy\bin` or MSIX `Packages\*\LocalCache\Local\agy\bin`.
pub fn resolve_agy_bin_in_local_app_data(local_app_data: &Path) -> Option<PathBuf> {
    let mut candidates = vec![local_app_data.join("agy").join("bin").join("agy.exe")];
    if let Ok(entries) = std::fs::read_dir(local_app_data.join("Packages")) {
        for entry in entries.flatten() {
            let path = entry.path().join("LocalCache").join("Local").join("agy").join("bin").join("agy.exe");
            candidates.push(path);
        }
    }
    let mut best: Option<(PathBuf, Option<std::time::SystemTime>)> = None;
    for candidate in candidates {
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().ok();
        let replace = match &best {
            None => true,
            Some((_, prev_mtime)) => match (mtime, *prev_mtime) {
                (Some(cur), Some(prev)) => cur > prev,
                (Some(_), None) => true,
                _ => false,
            },
        };
        if replace {
            best = Some((candidate, mtime));
        }
    }
    best.map(|(path, _)| path)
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
        if let Some(found) = resolve_agy_bin_in_local_app_data(Path::new(&local)) {
            return found;
        }
    }
    PathBuf::from("agy")
}

/// 会话专用 agent 目录名（`harness-<session_id>`）/ Safe session agent name.
pub fn agent_name_for_session(session_id: &str) -> String {
    let sanitized: String =
        session_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "harness-session".to_owned()
    } else {
        format!("harness-{trimmed}")
    }
}

/// 生成精简 `agent.md`（frontmatter 含 `excludeDefaultComponents: true`，绝不写 tools 白名单与 mcpServers）。
pub fn build_agent_markdown(agent_name: &str, system_layers: &[String], workspace_root: &str) -> String {
    build_agent_markdown_with_tools(agent_name, system_layers, workspace_root, &default_harness_tools())
}

pub(super) fn default_harness_tools() -> Vec<Value> {
    harness_types::features::bridge_tool_definitions(false, true, false, false)
        .iter()
        .map(
            |tool| json!({"name": tool["name"], "description": tool["description"], "inputSchema": tool["parameters"]}),
        )
        .collect()
}

// Elide primitive types inside nested objects while retaining optionality and enum choices.
fn signature_fields(schema: &Value, typed: bool) -> String {
    let Some(properties) = schema["properties"].as_object() else { return String::new() };
    let required: Vec<_> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    properties
        .iter()
        .map(|(name, field)| {
            let suffix = if required.contains(&name.as_str()) { "" } else { "?" };
            if typed || field.get("enum").is_some() || matches!(field["type"].as_str(), Some("array" | "object")) {
                format!("{name}{suffix}: {}", signature_type(field))
            } else {
                format!("{name}{suffix}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn signature_type(schema: &Value) -> String {
    if let Some(values) = schema["enum"].as_array() {
        return values
            .iter()
            .map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))
            .collect::<Vec<_>>()
            .join("|");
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
        let table: String =
            md.lines().filter(|line| line.starts_with("  - `")).map(|line| format!("{line}\n")).collect();
        let read = table.lines().find(|line| line.starts_with("  - `read(")).unwrap();
        assert!(read.contains("path: string") && read.contains("start?: integer"));
        let nested = json!({"type":"object", "properties":{
            "modes":{"type":"array","items":{"type":"object","properties":{
                "label":{"type":"string"}, "state":{"type":"string","enum":["a","b","c"]}
            },"required":["state"]}}
        },"required":["modes"]});
        assert_eq!(signature_fields(&nested, true), "modes: [{label?, state: a|b|c}]");
        let old_chars: usize = tools
            .iter()
            .map(|tool| {
                let name = tool["name"].as_str().unwrap();
                format!("  - `{name}`: `{}`\n", tool["inputSchema"]).chars().count()
            })
            .sum();
        let new_chars = table.chars().count();
        println!("AGY tool parameter table: {old_chars} -> {new_chars} characters");
        assert!(new_chars * 3 < old_chars, "signature table must stay compact");
    }
}

pub(super) fn build_agent_markdown_with_tools(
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
        if harness_tools::mcp::is_mcp_tool_name(name) {
            continue;
        }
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
pub fn write_session_agent(agents_dir: &Path, session_id: &str, content: &str) -> Result<PathBuf, ProviderError> {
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
pub fn cleanup_stale_harness_agents(_agents_dir: &Path) -> std::io::Result<usize> {
    Ok(0)
}

/// 写入可验证归属；只有同数据目录且数据库已无该会话才允许启动清理。/ Record ownership; cleanup requires the same data directory and a missing DB session.
pub fn write_owned_session_agent(
    dir: &Path,
    sid: &str,
    content: &str,
    owner: Option<&Path>,
) -> Result<PathBuf, ProviderError> {
    let path = write_session_agent(dir, sid, content)?;
    if let Some(owner) = owner {
        let owner = std::fs::canonicalize(owner).map_err(|e| ProviderError::Protocol { message: e.to_string() })?;
        let marker = serde_json::json!({"data_dir":owner.to_string_lossy(),"session_id":sid});
        std::fs::write(path.parent().unwrap().join("harness-owner.json"), marker.to_string())
            .map_err(|e| ProviderError::Protocol { message: e.to_string() })?;
    }
    Ok(path)
}

/// 不删除其他数据目录、数据库内仍存在、旧版未标记或标记损坏的 agent。/ Preserve foreign, live, legacy and malformed-marker agents.
pub fn cleanup_owned_harness_agents(
    dir: &Path,
    owner: &Path,
    sessions: &std::collections::BTreeSet<String>,
) -> std::io::Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let owner = std::fs::canonicalize(owner)?.to_string_lossy().into_owned();
    let mut removed = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("harness-") {
            continue;
        }
        let marker = std::fs::read(entry.path().join("harness-owner.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let Some(marker) = marker else {
            continue;
        };
        let Some(sid) = marker["session_id"].as_str() else {
            continue;
        };
        if marker["data_dir"].as_str() != Some(owner.as_str())
            || name != agent_name_for_session(sid)
            || sessions.contains(sid)
        {
            continue;
        }
        std::fs::remove_dir_all(entry.path())?;
        removed += 1;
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
    let Some(first_arg) = entry.get("args").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str)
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

pub(super) fn build_turn_settings_with_tools(tools: &[Value], extra_allow_rules: &[String]) -> String {
    let mut allow: Vec<String> = tools
        .iter()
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
pub fn format_interrupted_resume_prefix(last_active_tool: Option<&str>, new_prompt: &str) -> String {
    let tool = last_active_tool.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("无");
    format!("上一回合被用户中断，最后活跃工具为 {tool}，不要盲目重跑非幂等命令。\n\n{new_prompt}")
}

/// 解析 `agy usage --json` 输出为 `agy:gemini` 与 `agy:argon` 双桶。
pub fn parse_agy_usage_json(raw: &str) -> Result<AgyQuotaSnapshot, ProviderError> {
    let v: Value = serde_json::from_str(raw.trim())
        .map_err(|e| ProviderError::Protocol { message: format!("failed to parse agy /usage json: {e}") })?;
    let cmd_name = v.get("command").and_then(|c| c.get("name")).and_then(Value::as_str);
    if cmd_name != Some("usage") {
        return Err(ProviderError::Protocol { message: format!("unexpected /usage command response: {cmd_name:?}") });
    }
    let groups = v
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::Protocol {
        message: "agy /usage output missing command.data.groups".to_owned(),
    })?;

    let mut gemini = AgyBucketQuota { bucket_id: QuotaBucketId::new("agy:gemini"), five_hour: None, weekly: None };
    let mut argon = AgyBucketQuota { bucket_id: QuotaBucketId::new("agy:argon"), five_hour: None, weekly: None };

    let mut unknown_gemini = false;
    let mut unknown_argon = false;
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
            let Some(remaining_fraction) = b
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
            else {
                if gname.to_ascii_lowercase().contains("argon") || id.contains("argon") {
                    unknown_argon = true;
                } else if gname.to_ascii_lowercase().contains("gemini") || id.contains("gemini") {
                    unknown_gemini = true;
                }
                continue;
            };
            let reset_time = b.get("reset_time").and_then(Value::as_str).unwrap_or("").to_owned();
            let qw = QuotaWindow { id: id.clone(), name, window: window.clone(), remaining_fraction, reset_time };

            if gname.eq_ignore_ascii_case("Gemini Models") || id.starts_with("gemini-5h") || id == "gemini-weekly" {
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

    if unknown_gemini {
        gemini.five_hour = None;
        gemini.weekly = None;
    }
    if unknown_argon {
        argon.five_hour = None;
        argon.weekly = None;
    }
    Ok(AgyQuotaSnapshot { gemini, argon, raw_groups: Value::Array(groups.clone()) })
}

#[test]
fn an_exhausted_quota_names_the_reset_of_its_last_empty_window() {
    let window = |remaining_fraction, reset_time: &str| {
        let [id, name, window] = [(); 3].map(|()| String::new());
        Some(QuotaWindow { id, name, window, remaining_fraction, reset_time: reset_time.into() })
    };
    let quota = |five_hour, weekly| AgyBucketQuota { bucket_id: bucket_for_model("gemini"), five_hour, weekly };
    let (soon, late) = ("2026-11-16T05:00:00Z", "2026-11-16T04:00:00-08:00");
    assert_eq!(quota(window(0.0, soon), window(0.0, late)).usable_again_at(), Some(late));
    assert_eq!(quota(window(0.0, late), window(0.0, soon)).usable_again_at(), Some(late));
    assert_eq!(quota(window(0.0, soon), window(0.5, late)).usable_again_at(), Some(soon));
    assert_eq!(quota(window(0.5, soon), window(0.0, late)).usable_again_at(), Some(late));
    assert_eq!(quota(window(0.5, soon), window(0.5, late)).usable_again_at(), Some(soon));
    assert_eq!(quota(None, None).usable_again_at(), None);
}

#[cfg(test)]
mod resolve_agy_bin_tests {
    use super::resolve_agy_bin_in_local_app_data;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn finds_agy_in_msix_local_cache_and_prefers_newest_mtime() {
        let dir = std::env::temp_dir().join(format!(
            "harness-agy-bin-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let msix = dir
            .join("Packages")
            .join("Claude_pzs8sxrjxfjjc")
            .join("LocalCache")
            .join("Local")
            .join("agy")
            .join("bin")
            .join("agy.exe");
        fs::create_dir_all(msix.parent().unwrap()).unwrap();
        fs::write(&msix, b"msix-agy").unwrap();

        // When %LOCALAPPDATA%\agy\bin\agy.exe is absent, MSIX LocalCache copy must be found.
        assert_eq!(resolve_agy_bin_in_local_app_data(&dir), Some(msix.clone()));

        // When an older direct copy also exists, the newer MSIX copy must win.
        let direct = dir.join("agy").join("bin").join("agy.exe");
        fs::create_dir_all(direct.parent().unwrap()).unwrap();
        fs::write(&direct, b"old-direct-agy").unwrap();
        std::thread::sleep(Duration::from_millis(25));
        fs::write(&msix, b"newer-msix-agy").unwrap();
        assert_eq!(resolve_agy_bin_in_local_app_data(&dir), Some(msix));
        let _ = fs::remove_dir_all(&dir);
    }
}
