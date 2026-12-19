//! Claude official subscription bridge controller (`claude-bridge`, W13b).
//!
//! Drives the W13a stdio Node bridge (`bridge/claude/main.mjs`), which wraps
//! `@anthropic-ai/claude-agent-sdk` `query()` (primary) and official `claude` CLI (fallback).
//! Supports startup self-check with explicit degradation (never silent), `resumeSessionAt` rewind,
//! Idle-boundary transcript thinking tail-strip, and cross-turn session continuation.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{
    BackendAck, BackendCommand, BackendEvent, CallId, ModelEvent, NativeItem, OpenSession,
    OpenedBackend, ProviderError, QuotaBucketId, RequestCapabilities, SquashStrategy,
    ThinkingLevel, ThinkingTextAvailability, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::{BackendControl, BackendStream, BoxFuture, SessionBackendFactory};

/// 初始化与自检超时 / Default timeout for initialize + selfcheck RPC.
pub const DEFAULT_CLAUDE_INIT_TIMEOUT: Duration = Duration::from_secs(20);
/// 控制 RPC 默认超时 / Default timeout for control RPCs (strip_tail, interrupt, steer, shutdown).
pub const DEFAULT_CLAUDE_RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// 单回合流式等待默认超时 / Default turn stream timeout.
pub const DEFAULT_CLAUDE_TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 优雅停机超时 / Graceful shutdown wait before process-tree kill.
pub const DEFAULT_CLAUDE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// SPEC 5.2 / FEASIBILITY C3: 首轮与续接不可控固定开销常数 / Fixed overhead constants.
pub const CLAUDE_FIRST_TURN_FIXED_PREFIX_TOKENS: u64 = 870;
pub const CLAUDE_RESUME_FIXED_DELTA_TOKENS: u64 = 620;
pub const CLAUDE_CACHE_TTL_SECS: u64 = 3600;

/// Machine-wide native Claude channel. The SDK choices share one transcript directory.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeChannel {
    #[default]
    Sdk,
    SdkHarness,
    InteractiveCli,
}

impl ClaudeChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sdk => "sdk",
            Self::SdkHarness => "sdk_harness",
            Self::InteractiveCli => "interactive_cli",
        }
    }
}

/// Claude 桥接配置 / Configuration for `ClaudeBridge`.
#[derive(Clone, Debug)]
pub struct ClaudeBridgeConfig {
    pub node_bin: Option<PathBuf>,
    pub bridge_script: Option<PathBuf>,
    pub cli_executable: Option<PathBuf>,
    pub mcp_server_script: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub enable_thinking_tail_strip: bool,
    pub auto_strip_tail_on_idle: bool,
    pub init_timeout: Duration,
    pub rpc_timeout: Duration,
    pub turn_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub extra_env: Vec<(String, String)>,
}

impl ClaudeBridgeConfig {
    /// 解析生效的 Claude 配置目录（优先 `claude_config_dir`，其次 `extra_env["CLAUDE_CONFIG_DIR"]`）。
    /// Effective Claude config dir, honoring `extra_env["CLAUDE_CONFIG_DIR"]` when `claude_config_dir` is unset.
    pub fn effective_claude_config_dir(&self) -> Option<&Path> {
        self.claude_config_dir.as_deref().or_else(|| {
            self.extra_env
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"))
                .map(|(_, dir)| Path::new(dir))
        })
    }
}

impl Default for ClaudeBridgeConfig {
    fn default() -> Self {
        Self {
            node_bin: None,
            bridge_script: default_claude_bridge_script(),
            cli_executable: None,
            mcp_server_script: crate::agy_bridge::default_mcp_server_script()
                .map(|p| harness_process::path_for_node(&p).into_owned()),
            claude_config_dir: None,
            enable_thinking_tail_strip: true,
            auto_strip_tail_on_idle: true,
            init_timeout: DEFAULT_CLAUDE_INIT_TIMEOUT,
            rpc_timeout: DEFAULT_CLAUDE_RPC_TIMEOUT,
            turn_timeout: DEFAULT_CLAUDE_TURN_TIMEOUT,
            shutdown_timeout: DEFAULT_CLAUDE_SHUTDOWN_TIMEOUT,
            extra_env: Vec::new(),
        }
    }
}

/// 传递给子进程的每会话 MCP 端点与令牌 / Per-session MCP endpoint and token.
#[derive(Clone, Default)]
pub struct ClaudeMcpSessionEnv {
    pub catalog_id: Option<String>,
    pub catalog_tools: Vec<String>,
    pub endpoint: String,
    pub token: String,
    pub readonly: bool,
    pub disable_subagent: bool,
    pub allow_session_logs: bool,
    pub disable_browser: bool,
    pub on_turn_tool_cancel: Option<Arc<dyn Fn(CancellationToken) + Send + Sync>>,
    pub tool_activity: crate::tool_activity::ToolActivity,
}

impl std::fmt::Debug for ClaudeMcpSessionEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeMcpSessionEnv")
            .field("endpoint", &self.endpoint)
            .field("has_token", &(!self.token.is_empty()))
            .finish()
    }
}

/// Serialized only to the private Node bridge, not to the MCP child or the model.
#[derive(Clone)]
pub struct ClaudeContextHandoff(pub Value);
impl std::fmt::Debug for ClaudeContextHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("ClaudeContextHandoff(<private>)") }
}

/// 单回合执行选项 / Options for `ClaudeBridge::run_turn_with_options`.
#[derive(Clone, Debug)]
pub struct ClaudeTurnOptions {
    pub image_content: Vec<Value>,
    pub thinking: ThinkingLevel,
    pub effort_levels: Option<Vec<ThinkingLevel>>,
    /// Sealed checkpoint UUID reserved for this turn, bound to restore_session_id when provided.
    pub resume_session_at: Option<String>,
    /// 重启后从持久化存储读回的 claude_session_id；仅在内存中尚无会话时套用。
    /// Persisted claude_session_id restored after a restart (only applied when none is live).
    pub restore_session_id: Option<String>,
    pub use_safe_anchor: bool,
    pub system_squash: Option<String>,
    pub mcp_env: Option<ClaudeMcpSessionEnv>,
    pub streaming_input: bool,
    pub poll_quota: bool,
    /// 本会话的思考尾部开关，None 沿用桥接配置。/ Session tail-strip toggle; None inherits bridge configuration.
    pub enable_thinking_tail_strip: Option<bool>,
    pub cache_ttl_secs:Option<u64>,
    pub capture_cache_baseline: bool,
    pub context_handoff: Option<ClaudeContextHandoff>,
    pub input_boundary_endpoint: Option<String>,
    pub team_updates_endpoint: Option<String>,
    pub team_resume: bool,
    pub team_root: bool,
}

impl Default for ClaudeTurnOptions {
    fn default() -> Self {
        Self {
            image_content: Vec::new(),
            thinking: ThinkingLevel::Medium,
            effort_levels: None,
            resume_session_at: None,
            restore_session_id: None,
            use_safe_anchor: false,
            system_squash: None,
            mcp_env: None,
            streaming_input: true,
            poll_quota: false,
            enable_thinking_tail_strip: None,
            cache_ttl_secs:None,
            capture_cache_baseline: false,
            context_handoff:None,
            input_boundary_endpoint: None,
            team_updates_endpoint: None,
            team_resume: false,
            team_root: false,
        }
    }
}

impl ClaudeTurnOptions {
    pub fn with_thinking(thinking: ThinkingLevel) -> Self {
        Self {
            thinking,
            streaming_input: true,
            ..Self::default()
        }
    }
}

/// 自检告警条目 / Single warning emitted by bridge self-check or degradation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClaudeSelfCheckWarning {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub details: Value,
}

/// 启动自检报告（含明确的退化原因，严禁静默失败）/ Startup self-check report with explicit degradation details.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClaudeSelfCheckReport {
    pub available: bool,
    pub preferred_transport: String,
    pub sdk_available: bool,
    pub sdk_rewind_supported: bool,
    pub cli_available: bool,
    pub cli_version: Option<String>,
    pub cli_rewind_supported: bool,
    pub rewind_available: bool,
    pub can_tail_strip_thinking: bool,
    pub warnings: Vec<ClaudeSelfCheckWarning>,
    pub error: Option<String>,
    pub capabilities: RequestCapabilities,
}

impl ClaudeSelfCheckReport {
    pub fn degraded(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let mut caps = RequestCapabilities::claude_subscription();
        caps.rewind_available = false;
        caps.can_tail_strip_thinking = false;
        caps.thinking_counts_in_later_input = true;
        Self {
            available: false,
            preferred_transport: "none".to_owned(),
            sdk_available: false,
            sdk_rewind_supported: false,
            cli_available: false,
            cli_version: None,
            cli_rewind_supported: false,
            rewind_available: false,
            can_tail_strip_thinking: false,
            warnings: vec![ClaudeSelfCheckWarning {
                code: "CLAUDE_BRIDGE_STARTUP_DEGRADED".to_owned(),
                message: reason.clone(),
                details: json!({ "degraded": true }),
            }],
            error: Some(reason),
            capabilities: caps,
        }
    }
}

/// 尾部剥离执行结果 / Outcome of Idle-boundary tail thinking strip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeTailStripResult {
    pub changed: bool,
    pub stripped_blocks: usize,
    pub dropped_entries: usize,
    pub backup_path: Option<String>,
    pub reason: Option<String>,
}

/// 解析 Node 可执行文件路径 / Resolve Node.js binary path.
pub fn resolve_node_bin(configured: Option<&Path>) -> PathBuf {
    if let Some(p) = configured {
        return p.to_path_buf();
    }
    if let Ok(env_bin) = std::env::var("HARNESS_NODE_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from("node")
}

pub const CLAUDE_BRIDGE_DEPS_MISSING_HINT: &str =
    "Claude 桥依赖未安装：在 bridge/claude 下运行 npm ci";

/// 检查 Claude 桥依赖目录（`bridge/claude/node_modules`）是否存在。
/// Check whether the Claude bridge dependency directory (`bridge/claude/node_modules`) exists.
pub fn check_bridge_dependencies(bridge_script: Option<&Path>) -> Option<String> {
    let dir = bridge_script.and_then(|p| p.parent())?;
    if !dir.join("node_modules").is_dir() {
        return Some(CLAUDE_BRIDGE_DEPS_MISSING_HINT.to_owned());
    }
    None
}

/// 定位 `bridge/claude/main.mjs` / Locate `bridge/claude/main.mjs`.
pub fn default_claude_bridge_script() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("bridge/claude/main.mjs"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/claude/main.mjs"),
    ];
    for c in candidates {
        if c.is_file() {
            let resolved = std::fs::canonicalize(&c).unwrap_or(c);
            return Some(harness_process::path_for_node(&resolved).into_owned());
        }
    }
    None
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// 解析 Claude 配置目录（默认 `~/.claude`）/ Resolve Claude config directory.
pub fn resolve_claude_config_dir(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        return Some(p.to_path_buf());
    }
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    user_home_dir().map(|h| h.join(".claude"))
}

/// 计算与 Node `path.resolve(cwd).replace(/[^a-zA-Z0-9]/g, '-')` 一致的项目目录 slug。
pub fn compute_claude_project_slug(cwd: &Path) -> String {
    let resolved = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cleaned = harness_process::path_for_node(&resolved);
    cleaned
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// 推导 Claude 会话转写 `.jsonl` 默认路径 / Resolve default Claude session transcript path.
pub fn resolve_claude_transcript_path(
    claude_session_id: &str,
    cwd: &Path,
    configured_config_dir: Option<&Path>,
) -> Option<PathBuf> {
    let sid = claude_session_id.trim();
    if sid.is_empty() || !sid.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return None;
    }
    let config_dir = resolve_claude_config_dir(configured_config_dir)?;
    let slug = compute_claude_project_slug(cwd);
    Some(config_dir.join("projects").join(slug).join(format!("{sid}.jsonl")))
}

/// 规范化模型名称 / Normalize model ID or alias via unified CapabilityTable.
pub fn normalize_claude_model(model_id: &str) -> String {
    crate::capabilities::CapabilityTable::default().normalize_claude_model(model_id)
}

/// 将 `ThinkingLevel` 映射为 Claude `effort` 与 `max_thinking_tokens`（查统一能力表）。
pub fn thinking_level_to_bridge_params(
    model_id: &str,
    thinking: ThinkingLevel,
) -> (Option<&'static str>, Option<u64>) {
    let table = crate::capabilities::CapabilityTable::default();
    use crate::capabilities::{anthropic_upper_effort, AnthropicMaxEffort, AnthropicThinkingMode, ProviderThinkingMode};
    let thinking = match thinking {
        ThinkingLevel::XHigh | ThinkingLevel::Max => {
            let limit = match table.resolve("claude-bridge", "claude-bridge", model_id).map(|e| e.thinking_mode) {
                Some(ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Adaptive { max_effort, .. })) => max_effort,
                _ if model_id.to_ascii_lowercase().contains("haiku") => AnthropicMaxEffort::High,
                _ => AnthropicMaxEffort::Max,
            };
            anthropic_upper_effort(limit, thinking)
        }
        level => level,
    };
    bridge_effort_params(thinking)
}

fn bridge_effort_params(thinking: ThinkingLevel) -> (Option<&'static str>, Option<u64>) {
    match thinking {
        ThinkingLevel::Off => (None, Some(0)),
        ThinkingLevel::Low => (Some("low"), Some(1024)),
        ThinkingLevel::Medium => (Some("medium"), Some(4096)),
        ThinkingLevel::High => (Some("high"), Some(8192)),
        ThinkingLevel::XHigh => (Some("xhigh"), Some(16384)),
        ThinkingLevel::Max => (Some("max"), Some(16384)),
        ThinkingLevel::Persistent => (None, None),
    }
}

/// 剥离 `mcp__harness__` 前缀还原经典工具名 / Restore canonical tool name from MCP prefix.
pub fn restore_mcp_tool_name(raw_name: &str) -> String {
    harness_tools::mcp::restore_legacy_anode_tool_name(
        raw_name.strip_prefix("mcp__harness__").unwrap_or(raw_name),
    )
}

fn is_rate_limit_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("usage limit")
        || lower.contains("usage_limit")
        || lower.contains("out of usage credits")
        || lower.contains("insufficient_quota")
        || lower.contains("insufficient quota")
        || (lower.contains("hit your") && lower.contains("hour limit"))
}

fn is_auth_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("unauthorized")
        || lower.contains("not logged in")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
        || lower.contains("login required")
        || lower.contains("pty_login_required")
}

fn sanitize_path_token(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "session".to_owned()
    } else {
        s
    }
}

/// 从 `initialize` 响应解析自检报告与能力声明 / Parse selfcheck report from bridge `initialize` result.
pub fn parse_selfcheck_from_init_result(
    result: &Value,
    enable_thinking_tail_strip: bool,
) -> ClaudeSelfCheckReport {
    let sc = result.get("selfcheck").unwrap_or(result);
    let sdk = sc.get("sdk");
    let cli = sc.get("cli");

    let sdk_available = sdk
        .and_then(|s| s.get("available"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sdk_rewind_supported = sdk
        .and_then(|s| s.get("resume_session_at_supported"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let cli_available = cli
        .and_then(|c| c.get("available"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cli_version = cli
        .and_then(|c| c.get("version"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cli_rewind_supported = cli
        .and_then(|c| c.get("resume_session_at_supported"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let preferred_transport = result
        .get("preferred_transport")
        .or_else(|| sc.get("preferred_transport"))
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_owned();

    let rewind_available = result
        .get("capabilities")
        .and_then(|c| c.get("rewind_available"))
        .or_else(|| sc.get("rewind_available"))
        .and_then(Value::as_bool)
        .unwrap_or(sdk_rewind_supported || cli_rewind_supported);

    let raw_tail_strip = sc
        .get("can_tail_strip_thinking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cap_tail_strip = result
        .get("capabilities")
        .and_then(|c| c.get("can_tail_strip_thinking"))
        .and_then(Value::as_bool)
        .unwrap_or(raw_tail_strip && enable_thinking_tail_strip);

    let mut warnings: Vec<ClaudeSelfCheckWarning> = sc
        .get("warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|w| {
                    let code = w.get("code").and_then(Value::as_str)?.to_owned();
                    let message = w.get("message").and_then(Value::as_str).unwrap_or("").to_owned();
                    let details = w.get("details").cloned().unwrap_or(Value::Null);
                    Some(ClaudeSelfCheckWarning {
                        code,
                        message,
                        details,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let available = preferred_transport != "none" && (sdk_available || cli_available);
    let error = if !available {
        let sdk_err = sdk
            .and_then(|s| s.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("SDK unavailable");
        let cli_err = cli
            .and_then(|c| c.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("CLI unavailable");
        let msg = format!("No Claude transport available (sdk: {sdk_err}; cli: {cli_err})");
        if !warnings.iter().any(|w| w.code == "NO_TRANSPORT_AVAILABLE") {
            warnings.push(ClaudeSelfCheckWarning {
                code: "NO_TRANSPORT_AVAILABLE".to_owned(),
                message: msg.clone(),
                details: json!({ "sdk_error": sdk_err, "cli_error": cli_err }),
            });
        }
        Some(msg)
    } else if !rewind_available {
        let msg = warnings
            .iter()
            .find(|w| w.code == "REWIND_UNAVAILABLE_DEGRADED")
            .map(|w| w.message.clone())
            .unwrap_or_else(|| {
                "resumeSessionAt / --resume-session-at self-check failed; rewind degraded to window-handoff only".to_owned()
            });
        Some(msg)
    } else {
        None
    };

    if available && !rewind_available && !warnings.iter().any(|w|w.code=="REWIND_UNAVAILABLE_DEGRADED") {
        warnings.push(ClaudeSelfCheckWarning { code:"REWIND_UNAVAILABLE_DEGRADED".into(), message:"Claude 闪回自检未通过：自动闪回折叠不可用，已降级为仅换窗；仍可正常对话 / Rewind self-check failed; handoff only, chat remains available".into(), details:json!({"rewind_available":false}) });
    }
    if available && enable_thinking_tail_strip && !cap_tail_strip && !warnings.iter().any(|w|w.code=="TAIL_STRIP_UNAVAILABLE_DEGRADED") {
        warnings.push(ClaudeSelfCheckWarning { code:"TAIL_STRIP_UNAVAILABLE_DEGRADED".into(), message:"Claude 思考尾部剥离自检未通过：已保留原转写，不会声称剥离成功 / Tail-strip self-check failed; transcript retained".into(), details:json!({"can_tail_strip_thinking":false}) });
    }
    let mut caps = RequestCapabilities::claude_subscription();
    caps.squash_strategy = SquashStrategy::ResumeSessionAt;
    if let Some(vision) = result["capabilities"]["supports_vision"].as_bool() {
        caps.supports_vision = vision;
    }
    caps.rewind_available = rewind_available;
    caps.can_tail_strip_thinking = cap_tail_strip;
    caps.thinking_counts_in_later_input = !cap_tail_strip;
    caps.thinking_text_available = ThinkingTextAvailability::BestEffort;
    caps.cache_ttl_secs = CLAUDE_CACHE_TTL_SECS;
    if let Some(min_prefix) = result
        .get("capabilities")
        .and_then(|c| c.get("min_cacheable_prefix_tokens"))
        .and_then(Value::as_u64)
    {
        caps.min_cacheable_prefix_tokens = Some(min_prefix as u32);
    }

    ClaudeSelfCheckReport {
        available,
        preferred_transport,
        sdk_available,
        sdk_rewind_supported,
        cli_available,
        cli_version,
        cli_rewind_supported,
        rewind_available,
        can_tail_strip_thinking: cap_tail_strip,
        warnings,
        error,
        capabilities: caps,
    }
}

fn parse_claude_usage(usage: &Value, quota_bucket_id: &QuotaBucketId) -> TokenUsage {
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("input"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("output"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = usage
        .get("cache_read_input_tokens")
        .or_else(|| usage.get("cache_read"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut cache_write_tokens = usage
        .get("cache_creation_input_tokens")
        .or_else(|| usage.get("cache_write"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut cache_write_5m_tokens = None;
    let mut cache_write_1h_tokens = None;
    if let Some(cc) = usage.get("cache_creation").and_then(Value::as_object) {
        if let Some(v5) = cc.get("ephemeral_5m_input_tokens").and_then(Value::as_u64) {
            cache_write_5m_tokens = Some(v5);
        }
        if let Some(v1) = cc.get("ephemeral_1h_input_tokens").and_then(Value::as_u64) {
            cache_write_1h_tokens = Some(v1);
        }
        if usage.get("cache_creation_input_tokens").is_none() && usage.get("cache_write").is_none() {
            let sum = cache_write_5m_tokens.unwrap_or(0) + cache_write_1h_tokens.unwrap_or(0);
            if sum > 0 {
                cache_write_tokens = sum;
            }
        }
    }

    let reasoning_tokens = usage
        .get("output_tokens_details")
        .and_then(|d| d.get("thinking_tokens"))
        .or_else(|| usage.get("thinking"))
        .and_then(Value::as_u64);

    TokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens,
        cache_write_known: true,
        cache_write_5m_tokens,
        cache_write_1h_tokens,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: Some(quota_bucket_id.clone()),
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct TailStripGuard {
    strikes: u8,
    cooldown_turns_remaining: u8,
}

impl TailStripGuard {
    const RESTORED: Self = Self { strikes: 1, cooldown_turns_remaining: 0 };
    const PERMANENT: Self = Self { strikes: 2, cooldown_turns_remaining: 0 };

    fn from_value(value: Option<&Value>) -> Option<Self> {
        let guard: Self = serde_json::from_value(value?.clone()).ok()?;
        matches!((guard.strikes, guard.cooldown_turns_remaining), (1, 0..=3) | (2, 0))
            .then_some(guard)
    }

    fn is_degraded(self) -> bool {
        self.strikes >= 2 || self.cooldown_turns_remaining > 0
    }
}

/// Claude stdio 桥接与 `stream-json` 逐行解析器（可离线注入夹具测试）。
/// Line-by-line parser for both Node bridge event envelopes and raw Claude `stream-json` fixtures.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClaudeStreamParser {
    quota_bucket_id: QuotaBucketId,
    defer_finished_until_idle: bool,
    claude_session_id: Option<String>,
    open_tool_ids: HashSet<String>,
    last_assistant_uuid: Option<String>,
    partial_text_blocks: std::collections::HashSet<u64>,
    stream_message_id: String,
    streamed_text: HashMap<String, HashMap<u64,String>>,
    snapshot_text: HashMap<String, HashMap<usize, String>>,
    partial_thinking_blocks: std::collections::HashSet<u64>,
    #[serde(default)]
    streamed_thinking: HashMap<String, HashMap<u64, String>>,
    #[serde(default)]
    snapshot_thinking: HashMap<String, HashMap<usize, String>>,
    safe_rewind_anchor: Option<String>,
    observed_safe_anchors: Vec<String>,
    emitted_anchors: HashSet<String>,
    emitted_text_any: bool,
    emitted_usage_any: bool,
    emitted_finished: bool,
    pending_finished: Option<ModelEvent>,
    last_result_is_error: bool,
    last_result_error_msg: Option<String>,
    tail_strip_guard: Option<TailStripGuard>,
    tail_strip_degrade_reason: Option<String>,
    usage_by_message_id: HashMap<String, TokenUsage>,
    active_usage_message: Option<String>,
    prior_window_usage: Option<TokenUsage>,
    prior_window_is_partial: bool,
    context_snapshot_ids: HashSet<String>,
    cache_request_ids: HashSet<String>,
}

impl Default for ClaudeStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

fn claude_finished(native_finish_reason: Option<String>) -> ModelEvent {
    let reason = match native_finish_reason.as_deref() {
        Some("max_tokens" | "model_context_window_exceeded" | "length") => "length",
        _ => "stop",
    };
    ModelEvent::Finished { finish_reason: reason.into(), native_finish_reason }
}

impl ClaudeStreamParser {
    pub fn new() -> Self {
        Self {
            quota_bucket_id: QuotaBucketId::new("claude:weekly"),
            defer_finished_until_idle: false,
            claude_session_id: None,
            open_tool_ids: HashSet::new(),
            last_assistant_uuid: None,
            partial_text_blocks: Default::default(),
            stream_message_id: String::new(),
            streamed_text: Default::default(),
            snapshot_text: Default::default(),
            partial_thinking_blocks: Default::default(),
            streamed_thinking: Default::default(),
            snapshot_thinking: Default::default(),
            safe_rewind_anchor: None,
            observed_safe_anchors: Vec::new(),
            emitted_anchors: HashSet::new(),
            emitted_text_any: false,
            emitted_usage_any: false,
            emitted_finished: false,
            pending_finished: None,
            last_result_is_error: false,
            last_result_error_msg: None,
            tail_strip_guard: None,
            tail_strip_degrade_reason: None,
            usage_by_message_id: HashMap::new(),
            active_usage_message: None,
            prior_window_usage: None,
            prior_window_is_partial: false,
            context_snapshot_ids: HashSet::new(),
            cache_request_ids: HashSet::new(),
        }
    }

    pub fn with_defer_finished(mut self, defer: bool) -> Self {
        self.defer_finished_until_idle = defer;
        self
    }

    pub fn claude_session_id(&self) -> Option<&str> {
        self.claude_session_id.as_deref()
    }

    pub fn safe_rewind_anchor(&self) -> Option<&str> {
        self.safe_rewind_anchor.as_deref()
    }

    pub fn last_assistant_uuid(&self) -> Option<&str> {
        self.last_assistant_uuid.as_deref()
    }

    pub fn observed_safe_anchors(&self) -> &[String] {
        &self.observed_safe_anchors
    }

    pub fn is_tail_strip_degraded(&self) -> bool {
        self.tail_strip_guard.is_some_and(TailStripGuard::is_degraded)
    }

    /// 是否已产出终态（Finished 或错误）/ Whether a terminal event was already emitted.
    pub fn has_finished(&self) -> bool {
        self.emitted_finished
    }

    pub fn tail_strip_degrade_reason(&self) -> Option<&str> {
        self.tail_strip_degrade_reason.as_deref()
    }

    pub fn feed_line(&mut self, raw_line: &str) -> Vec<Result<BackendEvent, ProviderError>> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        self.feed_value(&v)
    }

    pub fn feed_value(&mut self, v: &Value) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        let top_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        if top_type == "event" {
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                if !sid.trim().is_empty() {
                    self.claude_session_id = Some(sid.to_owned());
                }
            }
            let event_name = v.get("event").and_then(Value::as_str).unwrap_or("");
            let data = v.get("data").unwrap_or(&Value::Null);
            match event_name {
                "state_changed" => {
                    let to = data
                        .get("to")
                        .and_then(Value::as_str)
                        .or_else(|| v.get("state").and_then(Value::as_str))
                        .unwrap_or("");
                    if !to.is_empty() {
                        out.push(Ok(BackendEvent::StateChanged {
                            state: to.to_owned(),
                        }));
                    }
                }
                "tail_strip_cache_check" => {
                    out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item:harness_types::NativeItem {backend:"claude-bridge".into(),kind:event_name.into(),payload:data.clone()} })));
                }
                "warning" => {
                    let code = data
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("WARNING");
                    let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
                    if code == "TAIL_STRIP_CACHE_MISS_DEGRADED" {
                        if self.is_tail_strip_degraded() {
                            return out;
                        }
                        self.tail_strip_guard = Some(TailStripGuard::from_value(
                            data.pointer("/details/tail_strip_guard"),
                        ).unwrap_or(TailStripGuard::PERMANENT));
                        self.tail_strip_degrade_reason = Some(msg.to_owned());
                    } else if code == "TAIL_STRIP_RESTORED" {
                        self.tail_strip_guard = Some(TailStripGuard::RESTORED);
                        self.tail_strip_degrade_reason = None;
                    }
                    out.push(Ok(BackendEvent::Warning {
                        message: format!("[{code}] {msg}"),
                    }));
                }
                "window_usage" => {
                    if !self.emitted_usage_any {
                        let raw = &data["usage"];
                        let rejected = data["rejected_candidate"] == true;
                        let usage = raw.as_object().map(|_| parse_claude_usage(raw, &self.quota_bucket_id));
                        self.prior_window_is_partial |= rejected || usage.is_none();
                        if rejected {
                            self.prior_window_usage = Self::sum_usage(self.prior_window_usage.take().into_iter().chain(usage));
                        } else {
                            self.prior_window_usage = if let Some(usage) = usage {
                                Self::sum_usage(self.prior_window_usage.take().into_iter().chain([usage]))
                            } else {
                                self.current_usage()
                            };
                            self.usage_by_message_id.clear();
                            self.active_usage_message = None;
                        }
                        out.extend(self.partial_usage().map(Ok));
                    }
                }
                "window_handoff" => {
                    if let Some(sid) = data["session_id"].as_str().filter(|v| !v.is_empty()) {
                        self.claude_session_id = Some(sid.to_owned());
                        self.last_assistant_uuid = None;
                        self.safe_rewind_anchor = None;
                        self.observed_safe_anchors.clear();
                        out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item: NativeItem {
                            backend: "claude-bridge".into(), kind: "window_handoff".into(), payload: data.clone(),
                        }})));
                    }
                }
                "stream_message" => {
                    self.parse_stream_message(data, &mut out);
                }
                "turn_completed" => {
                    if let Some(sid) = data.get("session_id").and_then(Value::as_str) {
                        if !sid.trim().is_empty() {
                            self.claude_session_id = Some(sid.to_owned());
                        }
                    }
                    if let Some(last_uuid) = data.get("last_assistant_uuid").and_then(Value::as_str)
                    {
                        if !last_uuid.is_empty() {
                            self.last_assistant_uuid = Some(last_uuid.to_owned());
                        }
                    }
                    if let Some(anchor) = data.get("safe_rewind_anchor").and_then(Value::as_str) {
                        if !anchor.is_empty() {
                            self.record_safe_anchor(anchor, &mut out);
                        }
                    }
                    let tail_strip_guard = TailStripGuard::from_value(data.get("tail_strip_guard"));
                    if let Some(cc) = data.get("cache_check").and_then(Value::as_object) {
                        if cc.get("degrade").and_then(Value::as_bool) == Some(true) {
                            let reason = cc
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or("post-strip cache_read degraded")
                                .to_owned();
                            if !self.is_tail_strip_degraded() {
                                out.push(Ok(BackendEvent::Warning {
                                    message: format!("[TAIL_STRIP_CACHE_MISS_DEGRADED] {reason}"),
                                }));
                            }
                            self.tail_strip_guard = Some(tail_strip_guard.unwrap_or(TailStripGuard::PERMANENT));
                            self.tail_strip_degrade_reason = Some(reason);
                        }
                    }
                    if let Some(guard) = tail_strip_guard {
                        // Refresh the cooldown snapshot so it survives a bridge process replacement.
                        self.tail_strip_guard = Some(guard);
                        if !guard.is_degraded() {
                            self.tail_strip_degrade_reason = None;
                        }
                    }
                    if !self.emitted_usage_any {
                        if let Some(u) = data
                            .get("usage")
                            .and_then(|u| {
                                u.get("resultUsage").filter(|v| v.is_object()).or_else(|| {
                                    // A single last request cannot replace an observed turn total.
                                    u.get("lastRequest").filter(|v| self.usage_by_message_id.is_empty() && self.prior_window_usage.is_none() && v.is_object())
                                })
                            })
                        {
                            self.emitted_usage_any = true;
                            out.push(Ok(BackendEvent::Model(ModelEvent::Usage {
                                usage: parse_claude_usage(u, &self.quota_bucket_id),
                            })));
                        }
                    }
                    let is_error = data
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !self.emitted_text_any {
                        if let Some(txt) = data.get("result_text").and_then(Value::as_str) {
                            if !txt.is_empty() && !is_error {
                                self.emitted_text_any = true;
                                out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta {
                                    text: txt.to_owned(),
                                })));
                            }
                        }
                    }
                    if !self.emitted_finished {
                        if is_error {
                            let err_msg = data
                                .get("result_text")
                                .and_then(Value::as_str)
                                .unwrap_or("Claude turn completed with is_error=true");
                            self.last_result_is_error = true;
                            self.last_result_error_msg = Some(err_msg.to_owned());
                            if !self.defer_finished_until_idle {
                                self.emitted_finished = true;
                                out.push(Err(classify_claude_error(err_msg, false)));
                            }
                        } else if self.pending_finished.is_none() || data["batch_boundary_end"] == true {
                            let reason = if data["batch_boundary_end"] == true { "harness_batch_boundary_end" }
                                else { data["stop_reason"].as_str().unwrap_or("success") };
                            let fin = claude_finished(Some(reason.to_owned()));
                            if self.defer_finished_until_idle {
                                self.pending_finished = Some(fin);
                            } else {
                                self.emitted_finished = true;
                                out.push(Ok(BackendEvent::Model(fin)));
                            }
                        }
                    }
                }
                "tail_stripped" => {
                    out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item:harness_types::NativeItem {backend:"claude-bridge".into(),kind:"tail_stripped".into(),payload:data.clone()} })));
                    if data.get("changed").and_then(Value::as_bool) == Some(true) {
                        let stripped = data
                            .get("strippedBlocks")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let dropped = data
                            .get("droppedEntries")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        out.push(Ok(BackendEvent::StateChanged {
                            state: format!("tail_stripped:{stripped}:{dropped}"),
                        }));
                    }
                }
                "error" => {
                    let code = data
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("BRIDGE_ERROR");
                    let msg = data
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Bridge error");
                    let fatal = data.get("fatal").and_then(Value::as_bool).unwrap_or(false);
                    if fatal {
                        out.push(Err(classify_claude_error(&format!("[{code}] {msg}"), true)));
                    } else {
                        out.push(Ok(BackendEvent::Warning {
                            message: format!("[{code}] {msg}"),
                        }));
                    }
                }
                _ => {}
            }
            return out;
        }

        self.parse_stream_message(v, &mut out);
        out
    }

    fn record_safe_anchor(
        &mut self,
        uuid: &str,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        self.safe_rewind_anchor = Some(uuid.to_owned());
        if !self.observed_safe_anchors.iter().any(|a| a == uuid) {
            self.observed_safe_anchors.push(uuid.to_owned());
        }
        if self.emitted_anchors.insert(uuid.to_owned()) {
            out.push(Ok(BackendEvent::CheckpointCaptured {
                backend_checkpoint_ref: uuid.to_owned(),
            }));
        }
    }

    fn observe_cache_request(
        &mut self,
        message: &Value,
        usage: &TokenUsage,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if message["model"] == "<synthetic>" { return; }
        if let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) {
            if self.cache_request_ids.insert(id.to_owned()) {
                out.push(Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage {
                    cache_read_tokens: usage.cache_read_tokens,
                    cache_write_tokens: usage.cache_write_tokens,
                })));
            }
        }
    }

    fn parse_stream_message(
        &mut self,
        v: &Value,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
            if !sid.trim().is_empty() {
                self.claude_session_id = Some(sid.to_owned());
            }
        }
        let actual = v["message"]["model"].as_str().or_else(||v["model"].as_str())
            .map(str::to_owned).or_else(||v["modelUsage"].as_object().filter(|m|m.len()==1).and_then(|m|m.keys().next().cloned()));
        if let Some(model)=actual.filter(|model| model != "<synthetic>" && v["parent_tool_use_id"].is_null()) {
            out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {item: NativeItem {
                backend:"claude-bridge".into(),kind:"actual_model".into(),payload:json!({"model":model}),
            }})));
        }
        let msg_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        match msg_type {
            "stream_event" => {
                let event=&v["event"];
                if event["type"] == "message_start" {
                    self.partial_text_blocks.clear();
                    self.partial_thinking_blocks.clear();
                    let message = &event["message"];
                    self.stream_message_id = message["id"].as_str().map(str::to_owned)
                        .unwrap_or_else(|| format!("anonymous-{}", self.streamed_text.len()));
                    let raw = &message["usage"];
                    if !self.emitted_usage_any && v["parent_tool_use_id"].is_null() {
                        self.active_usage_message = message["id"].as_str()
                            .filter(|id| !id.is_empty() && message["model"] != "<synthetic>").map(str::to_owned);
                        if let Some(id) = self.active_usage_message.as_deref() {
                            out.push(Ok(BackendEvent::Model(crate::response_observation::sdk(id, "start", raw, &Value::Null))));
                        }
                        if let Some(id) = self.active_usage_message.clone().filter(|_| raw["input_tokens"].is_u64()) {
                            let usage = parse_claude_usage(raw, &self.quota_bucket_id);
                            if raw["output_tokens"].is_u64() {
                                self.record_usage_snapshot(&id, usage, out);
                            } else {
                                // Cache the start counters for a later output-only delta;
                                // this transport has not reported an output snapshot yet.
                                self.usage_by_message_id.entry(id).or_insert(usage);
                            }
                        }
                    }
                    // Prefer input-side usage on the start frame. If the transport omits
                    // cache counters there, the assistant snapshot is the fallback.
                    if !self.emitted_usage_any && v["parent_tool_use_id"].is_null()
                        && raw["input_tokens"].is_u64()
                        && (raw["cache_read_input_tokens"].is_u64()
                            || raw["cache_creation_input_tokens"].is_u64())
                    {
                        let usage = parse_claude_usage(raw, &self.quota_bucket_id);
                        self.observe_cache_request(message, &usage, out);
                    }
                }
                if matches!(event["type"].as_str(), Some("message_delta" | "message_stop"))
                    && !self.emitted_usage_any && v["parent_tool_use_id"].is_null() {
                    if let Some(id) = self.active_usage_message.as_deref() {
                        let phase = if event["type"] == "message_stop" { "stop" } else { "delta" };
                        out.push(Ok(BackendEvent::Model(crate::response_observation::sdk(id, phase, &event["usage"], &Value::Null))));
                    }
                }
                if event["type"] == "message_delta" && !self.emitted_usage_any && v["parent_tool_use_id"].is_null() {
                    if let Some(id) = self.active_usage_message.clone() {
                        if let Some(usage) = event.get("usage").filter(|usage| usage.is_object()) {
                            if self.usage_by_message_id.contains_key(&id) || usage["input_tokens"].is_u64() {
                                self.record_usage_snapshot(&id, parse_claude_usage(usage, &self.quota_bucket_id), out);
                            }
                        }
                    }
                }
                if event["type"]=="content_block_delta" {
                    let index=event["index"].as_u64().unwrap_or(0);
                    if let Some(text)=event["delta"]["text"].as_str(){self.partial_text_blocks.insert(index);self.streamed_text.entry(self.stream_message_id.clone()).or_default().entry(index).or_default().push_str(text);self.emitted_text_any=true;out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta{text:text.into()})));}
                    if let Some(text)=event["delta"]["thinking"].as_str(){self.partial_thinking_blocks.insert(index);self.streamed_thinking.entry(self.stream_message_id.clone()).or_default().entry(index).or_default().push_str(text);out.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta{text:text.into()})));}
                }
            }
            "system" => {}
            "assistant" => {
                let Some(message) = v.get("message") else {
                    return;
                };
                if let Some(content) = message.get("content").and_then(Value::as_array) {
                    for (index,block) in content.iter().enumerate() {
                        let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                        match btype {
                            "text" => {
                                if let Some(text) = block.get("text").and_then(Value::as_str) {
                                    // SDK 快照可能压缩 thinking/tool 块后的索引；按原生消息身份和已发文本对齐。
                                    // SDK snapshots can compact thinking/tool indices; reconcile by native message identity and emitted text.
                                    let native_id=message["id"].as_str().or_else(||v["uuid"].as_str()).unwrap_or(&self.stream_message_id).to_owned();
                                    let snapshots = self.snapshot_text.entry(native_id.clone()).or_default();
                                    if snapshots.get(&index).is_some_and(|prior|prior==text){continue;}
                                    let previous=snapshots.insert(index,text.to_owned());
                                    if previous.as_deref().is_some_and(|prior|prior.starts_with(text)){continue;}
                                    let streamed=self.streamed_text.get(&native_id).or_else(||if message["id"].is_null(){self.streamed_text.get(&self.stream_message_id)}else{None});
                                    let emitted=streamed.into_iter().flat_map(|blocks|blocks.values()).map(String::as_str).chain(previous.as_deref()).filter(|prior|text.starts_with(*prior)).map(str::len).max().unwrap_or(0);
                                    let text=&text[emitted..];
                                    if !text.is_empty() {
                                        self.emitted_text_any = true;
                                        out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta {
                                            text: text.to_owned(),
                                        })));
                                    }
                                }
                            }
                            "thinking" => {
                                let thinking_txt =
                                    block.get("thinking").and_then(Value::as_str).unwrap_or("");
                                if !thinking_txt.is_empty() {
                                    let native_id = message["id"]
                                        .as_str()
                                        .or_else(|| v["uuid"].as_str())
                                        .unwrap_or(&self.stream_message_id)
                                        .to_owned();
                                    let snapshots =
                                        self.snapshot_thinking.entry(native_id.clone()).or_default();
                                    let duplicate = snapshots
                                        .get(&index)
                                        .is_some_and(|prior| prior == thinking_txt);
                                    if !duplicate {
                                        let previous =
                                            snapshots.insert(index, thinking_txt.to_owned());
                                        if !previous
                                            .as_deref()
                                            .is_some_and(|prior| prior.starts_with(thinking_txt))
                                        {
                                            let streamed = self
                                                .streamed_thinking
                                                .get(&native_id)
                                                .or_else(|| {
                                                    if message["id"].is_null() {
                                                        self.streamed_thinking
                                                            .get(&self.stream_message_id)
                                                    } else {
                                                        None
                                                    }
                                                });
                                            let emitted = streamed
                                                .into_iter()
                                                .flat_map(|blocks| blocks.values())
                                                .map(String::as_str)
                                                .chain(previous.as_deref())
                                                .filter(|prior| thinking_txt.starts_with(*prior))
                                                .map(str::len)
                                                .max()
                                                .unwrap_or(0);
                                            let delta = &thinking_txt[emitted..];
                                            if !delta.is_empty() {
                                                out.push(Ok(BackendEvent::Model(
                                                    ModelEvent::ReasoningDelta {
                                                        text: delta.to_owned(),
                                                    },
                                                )));
                                            }
                                        }
                                    }
                                }
                                let sig =
                                    block.get("signature").and_then(Value::as_str).unwrap_or("");
                                if !sig.is_empty() {
                                    out.push(Ok(BackendEvent::Model(
                                        ModelEvent::NativeItemCaptured {
                                            item: NativeItem {
                                                backend: "claude-bridge".to_owned(),
                                                kind: "thinking".to_owned(),
                                                payload: block.clone(),
                                            },
                                        },
                                    )));
                                }
                            }
                            "redacted_thinking" => {
                                out.push(Ok(BackendEvent::Model(
                                    ModelEvent::NativeItemCaptured {
                                        item: NativeItem {
                                            backend: "claude-bridge".to_owned(),
                                            kind: "redacted_thinking".to_owned(),
                                            payload: block.clone(),
                                        },
                                    },
                                )));
                            }
                            "tool_use" => {
                                let id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                if !id.is_empty() {
                                    self.open_tool_ids.insert(id.clone());
                                }
                                let raw_name =
                                    block.get("name").and_then(Value::as_str).unwrap_or("unknown");
                                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                                out.push(Ok(BackendEvent::Model(ModelEvent::ToolCall {
                                    call_id: CallId::new(if id.is_empty() {
                                        "tool_unknown".to_owned()
                                    } else {
                                        id
                                    }),
                                    name: restore_mcp_tool_name(raw_name),
                                    input,
                                })));
                            }
                            _ => {}
                        }
                    }
                }

                if !self.emitted_usage_any
                    && v["parent_tool_use_id"].is_null()
                    && message["model"] != "<synthetic>"
                {
                    if let Some(mid) = message["id"].as_str().filter(|id| !id.is_empty()) {
                        out.push(Ok(BackendEvent::Model(crate::response_observation::sdk(mid, "assistant", &message["usage"], &message["content"]))));
                    }
                    if let (Some(mid), Some(raw_usage)) = (
                        message["id"].as_str().filter(|id| !id.is_empty()),
                        message.get("usage").filter(|u| u["input_tokens"].is_u64()),
                    ) {
                        let usage = parse_claude_usage(raw_usage, &self.quota_bucket_id);
                        self.observe_cache_request(message, &usage, out);
                        // A context sample describes one request, not the whole turn.
                        if self.context_snapshot_ids.insert(mid.to_owned()) {
                            out.push(Ok(BackendEvent::Model(ModelEvent::ContextSnapshot {
                                input_tokens: usage.total_input_tokens(),
                            })));
                        }
                        if raw_usage["output_tokens"].is_u64() {
                            self.record_usage_snapshot(mid, usage, out);
                        }
                    }
                }

                if let Some(uuid) = v.get("uuid").and_then(Value::as_str) {
                    if !uuid.is_empty() {
                        self.last_assistant_uuid = Some(uuid.to_owned());
                        let survives_strip = message
                            .get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|content| {
                                content.iter().any(|block| {
                                    block.get("type").and_then(Value::as_str).is_some_and(|kind| {
                                        !matches!(kind, "thinking" | "redacted_thinking")
                                    })
                                })
                            });
                        if self.open_tool_ids.is_empty() && survives_strip {
                            self.record_safe_anchor(uuid, out);
                        }
                    }
                }
            }
            "user" => {
                if let Some(content) = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in content {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                            if let Some(tid) = block.get("tool_use_id").and_then(Value::as_str) {
                                self.open_tool_ids.remove(tid);
                            }
                        }
                    }
                }
            }
            "result" => {
                let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                if let Some(raw) = v.get("harness_window_result_usage") {
                    self.emitted_usage_any = true;
                    let usage = if raw.is_object() {
                        Self::sum_usage(self.prior_window_usage.iter().cloned().chain([parse_claude_usage(raw, &self.quota_bucket_id)]))
                    } else {
                        self.current_usage()
                    };
                    if let Some(usage) = usage {
                        out.push(Ok(BackendEvent::Model(if self.prior_window_is_partial || raw.is_null() {
                            ModelEvent::PartialUsage { usage }
                        } else {
                            ModelEvent::Usage { usage }
                        })));
                    }
                } else if let Some(u) = v.get("usage").filter(|v| v.is_object()) {
                    self.emitted_usage_any = true;
                    out.push(Ok(BackendEvent::Model(ModelEvent::Usage {
                        usage: parse_claude_usage(u, &self.quota_bucket_id),
                    })));
                }
                if is_error {
                    let err_msg = v
                        .get("result")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            v.get("errors")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join("; ")
                                })
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| "Claude result returned is_error=true".to_owned());
                    self.last_result_is_error = true;
                    self.last_result_error_msg = Some(err_msg.clone());
                    if !self.defer_finished_until_idle {
                        self.emitted_finished = true;
                        out.push(Err(classify_claude_error(&err_msg, false)));
                    }
                    return;
                }

                if !self.emitted_text_any {
                    if let Some(res_text) = v.get("result").and_then(Value::as_str) {
                        if !res_text.is_empty() {
                            self.emitted_text_any = true;
                            out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta {
                                text: res_text.to_owned(),
                            })));
                        }
                    }
                }
                let native_finish = if v["harness_batch_boundary_end"].as_bool() == Some(true) {
                    Some("harness_batch_boundary_end".to_owned())
                } else {
                    v["stop_reason"].as_str().or_else(|| v["subtype"].as_str()).map(str::to_owned)
                };
                let fin = claude_finished(native_finish);
                if self.defer_finished_until_idle {
                    self.pending_finished = Some(fin);
                } else {
                    self.emitted_finished = true;
                    out.push(Ok(BackendEvent::Model(fin)));
                }
            }
            _ => {}
        }
    }

    // The stream delta and assistant snapshots may report different subsets of
    // cumulative counters for one request. Do not let a stale snapshot or an
    // output-only delta erase counters already observed for this message.
    fn record_usage_snapshot(&mut self, id: &str, mut usage: TokenUsage, out: &mut Vec<Result<BackendEvent, ProviderError>>) {
        if let Some(prev) = self.usage_by_message_id.get(id) {
            usage.input_tokens = usage.input_tokens.max(prev.input_tokens);
            usage.output_tokens = usage.output_tokens.max(prev.output_tokens);
            usage.cache_read_tokens = usage.cache_read_tokens.max(prev.cache_read_tokens);
            usage.cache_write_tokens = usage.cache_write_tokens.max(prev.cache_write_tokens);
            let max_known = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a,b)| a.max(b)).or(a).or(b);
            usage.cache_write_5m_tokens = max_known(usage.cache_write_5m_tokens, prev.cache_write_5m_tokens);
            usage.cache_write_1h_tokens = max_known(usage.cache_write_1h_tokens, prev.cache_write_1h_tokens);
            usage.reasoning_tokens = max_known(usage.reasoning_tokens, prev.reasoning_tokens);
            if prev == &usage { return; }
        }
        self.usage_by_message_id.insert(id.to_owned(), usage);
        out.extend(self.partial_usage().map(Ok));
    }

    // Sum distinct requests and already settled windows as a lower bound.
    // The final SDK result replaces it rather than adding to it.
    fn partial_usage(&self) -> Option<BackendEvent> {
        self.current_usage().map(|usage| BackendEvent::Model(ModelEvent::PartialUsage { usage }))
    }

    fn current_usage(&self) -> Option<TokenUsage> {
        Self::sum_usage(self.prior_window_usage.iter().chain(self.usage_by_message_id.values()).cloned())
    }

    fn sum_usage(mut samples: impl Iterator<Item = TokenUsage>) -> Option<TokenUsage> {
        let mut total = samples.next()?;
        let sum_known = |a: Option<u64>, b: Option<u64>| Some(a?.saturating_add(b?));
        for sample in samples {
            total.input_tokens = total.input_tokens.saturating_add(sample.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(sample.output_tokens);
            total.cache_read_tokens = total.cache_read_tokens.saturating_add(sample.cache_read_tokens);
            total.cache_write_tokens = total.cache_write_tokens.saturating_add(sample.cache_write_tokens);
            total.cache_write_known &= sample.cache_write_known;
            total.reasoning_tokens = sum_known(total.reasoning_tokens, sample.reasoning_tokens);
            total.cache_write_5m_tokens = sum_known(total.cache_write_5m_tokens, sample.cache_write_5m_tokens);
            total.cache_write_1h_tokens = sum_known(total.cache_write_1h_tokens, sample.cache_write_1h_tokens);
        }
        Some(total)
    }

    /// 当桥接状态机回到 `Idle` 时刷新缓冲的 `Finished`。
    pub fn flush_on_idle(&mut self) -> Option<Result<BackendEvent, ProviderError>> {
        if self.emitted_finished {
            return None;
        }
        if self.last_result_is_error {
            self.emitted_finished = true;
            let msg = self
                .last_result_error_msg
                .take()
                .unwrap_or_else(|| "Claude turn failed".to_owned());
            return Some(Err(classify_claude_error(&msg, false)));
        }
        if let Some(fin) = self.pending_finished.take() {
            self.emitted_finished = true;
            return Some(Ok(BackendEvent::Model(fin)));
        }
        None
    }

    /// 进程意外提前 EOF 时收尾 / Finalize on unexpected bridge EOF.
    pub fn finish_on_eof(&mut self, detail: Option<&str>) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        if self.emitted_finished {
            return out;
        }
        if let Some(ev) = self.flush_on_idle() {
            out.push(ev);
            return out;
        }
        let msg = detail
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "claude-bridge stream ended unexpectedly before Idle/result".to_owned());
        out.push(Err(ProviderError::Transport {
            message: msg,
            retryable: true,
        }));
        out
    }
}

fn classify_claude_error(msg: &str, retryable_default: bool) -> ProviderError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("overloaded_error") || lower.contains("http 529") {
        ProviderError::Transport {
            message: msg.to_owned(),
            retryable: true,
        }
    } else if is_rate_limit_text(msg) {
        ProviderError::RateLimited {
            message: msg.to_owned(),
            retry_after_ms: None,
        }
    } else if is_auth_error_text(msg) {
        ProviderError::AuthRequired {
            message: msg.to_owned(),
        }
    } else {
        ProviderError::Transport {
            message: msg.to_owned(),
            retryable: retryable_default,
        }
    }
}

#[test]
fn claude_usage_exhaustion_is_rate_limited_and_preserves_reset_detail() {
    for detail in [
        "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore) · out of usage credits",
        "Usage limit reached. Resets at 4:20am (Asia/Singapore)",
    ] {
        assert!(matches!(classify_claude_error(detail, false),
            ProviderError::RateLimited { message, .. } if message == detail));
    }
    assert!(matches!(classify_claude_error("connection lost", false), ProviderError::Transport { .. }));
}

#[test]
fn claude_keepalive_rpc_rate_limit_keeps_provider_reset() {
    // BridgeProcessClient maps failed cache_keepalive RPCs using this same classifier.
    let detail = r#"[KEEPALIVE_FAILED] API Error: 429 {"type":"error","error":{"type":"rate_limit_error","reset_at_ms":46000}}"#;
    let ProviderError::RateLimited { message, retry_after_ms } = classify_claude_error(detail, false) else {
        panic!("SDK rate limit was not typed");
    };
    assert_eq!(retry_after_ms, None);
    assert_eq!(super::quota_reset_from_message(&message, 1000), Some(46_000));
    assert!(matches!(classify_claude_error("[KEEPALIVE_FAILED] Ephemeral query failed or ended without result", false),
        ProviderError::Transport { .. }));
}

#[test]
fn claude_overload_takes_precedence_over_rate_limit_text() {
    for detail in [r#"API Error: 429 {"type":"overloaded_error"}"#, "HTTP 529: Overloaded"] {
        assert!(matches!(classify_claude_error(detail, false),
            ProviderError::Transport { message, retryable: true } if message == detail));
    }
    assert!(matches!(classify_claude_error("API Error: 429 insufficient_quota", false),
        ProviderError::RateLimited { message, .. } if message.contains("insufficient_quota")));
}

/// 终止子进程树 / Kill process tree（共享实现在 harness-process）。
pub use harness_process::kill_process_tree;

/// 已启动的 Claude Node 桥接进程抽象 / Spawned Claude Node bridge handle.
pub struct SpawnedClaudeBridge {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub kill: Arc<dyn Fn() + Send + Sync>,
}

/// Claude Node 桥接启动抽象（支持测试注入离线 Mock / Fixture）/ Process runner trait for `ClaudeBridge`.
pub trait ClaudeBridgeRunner: Send + Sync + 'static {
    fn supports_hot_attach(&self) -> bool { false }

    /// Only a keeper-owned SDK turn carries a stable bridge identity. Probes
    /// remain anonymous, so they can never be mistaken for a parked query.
    fn spawn_session(&self, _session_id: &str, node: &Path, script: &Path, cwd: &Path,
        env: &[(String, String)]) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.spawn(node, script, cwd, env)
    }

    fn attach_session(&self, _session_id: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
        Err(ProviderError::CapabilityUnsupported { capability: "running Claude bridge attach".into() })
    }

    fn spawn(
        &self,
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError>;
}

/// 真实系统 Node 桥接启动器 / Production `ClaudeBridgeRunner` spawning `node bridge/claude/main.mjs`.
pub struct SystemClaudeBridgeRunner;

/// Opt in with a mounted file; the parent never exports the credential.
pub fn claude_api_key_mode() -> bool {
    std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE").is_some()
}

fn read_claude_api_key(path: &Path) -> Result<String, ProviderError> {
    let invalid = || ProviderError::Protocol { message: "Claude API key file is unreadable or invalid".into() };
    let raw = std::fs::read_to_string(path).map_err(|_| invalid())?;
    parse_claude_api_key(&raw)
}

fn parse_claude_api_key(raw: &str) -> Result<String, ProviderError> {
    let invalid = || ProviderError::Protocol { message: "Claude API key file is unreadable or invalid".into() };
    let key = raw.trim_end_matches(['\r', '\n']);
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) { return Err(invalid()); }
    Ok(key.to_owned())
}

#[test]
fn claude_api_key_file_fails_closed() {
    for bad in ["", "  ", "dummy\nsecond"] {
        assert!(parse_claude_api_key(bad).is_err());
    }
    assert_eq!(parse_claude_api_key("offline-example\r\n").unwrap(), "offline-example");
}

impl ClaudeBridgeRunner for SystemClaudeBridgeRunner {
    fn spawn(
        &self,
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        Self::spawn_system(node_bin, script_path, cwd, env_vars, false)
    }
}

impl SystemClaudeBridgeRunner {
    /// The keeper must own the whole Windows tree through the bridge's own Job.
    /// Do not fall back to an unmanaged spawn when it cannot be created or assigned.
    pub fn spawn_keeper_owned(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        Self::spawn_system(node_bin, script_path, cwd, env_vars, true)
    }

    fn spawn_system(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
        #[cfg_attr(not(windows), allow(unused_variables))] require_job: bool,
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        if !script_path.is_file() {
            return Err(ProviderError::Protocol {
                message: format!(
                    "claude-bridge script not found: {}",
                    script_path.display()
                ),
            });
        }
        let api_file = std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE");
        let oauth_file = std::env::var_os("HARNESS_CLAUDE_OAUTH_TOKEN_FILE");
        if api_file.is_some() && oauth_file.is_some() {
            return Err(ProviderError::Protocol { message: "choose only one mounted Claude credential".into() });
        }
        let api_key = api_file.map(|file| read_claude_api_key(Path::new(&file))).transpose()?;
        let oauth_token = oauth_file.map(|file| read_claude_api_key(Path::new(&file)).map_err(|_|
            ProviderError::Protocol {message:"Claude OAuth token file is unreadable or invalid".into()})).transpose()?;
        let cleaned_script = harness_process::path_for_node(script_path);
        let node_bin = harness_process::path_for_node(node_bin);
        // Node 桥接进程同样放进 kill-on-close Job Object（其内部 claude 子进程一并纳入）。
        let build_cmd = || {
            let mut cmd = harness_process::command(node_bin.as_os_str());
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            cmd.arg(cleaned_script.as_os_str());
            for key in ["ANTHROPIC_AUTH_TOKEN","ANTHROPIC_API_KEY","ANTHROPIC_BASE_URL","ANTHROPIC_DEFAULT_HAIKU_MODEL","ANTHROPIC_DEFAULT_OPUS_MODEL","ANTHROPIC_DEFAULT_SONNET_MODEL","ANTHROPIC_MODEL","ANTHROPIC_SMALL_FAST_MODEL","CLAUDE_CODE_SUBAGENT_MODEL"] {cmd.env_remove(key);}
            if cwd.is_dir() {
                cmd.current_dir(harness_process::path_for_node(cwd).as_ref());
            }
            for (k, v) in env_vars {
                if k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
                    cmd.env(k, harness_process::path_for_node(Path::new(v)).as_os_str());
                } else {
                    cmd.env(k, v);
                }
            }
            if let Some(token) = &oauth_token {
                // Resolve mounted benchmark credentials only at the bridge boundary.
                // Never put them on a process command line or into provider logs.
                for name in ["HARNESS_CLAUDE_OAUTH_TOKEN_FILE","CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR","ANTHROPIC_AUTH_TOKEN","ANTHROPIC_API_KEY",
                    "HARNESS_CLAUDE_API_KEY_MODE","CLAUDE_CODE_USE_BEDROCK","CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY"] {cmd.env_remove(name);}
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", token);
            }
            if let Some(key) = &api_key {
                for name in ["CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL",
                    "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
                    "HARNESS_CLAUDE_API_KEY_FILE"] {
                    cmd.env_remove(name);
                }
                cmd.env("ANTHROPIC_API_KEY", key).env("HARNESS_CLAUDE_API_KEY_MODE", "1");
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd
        };

        #[cfg(windows)]
        let mut job = None;
        #[cfg(windows)]
        let spawn = if require_job {
            crate::process_job::spawn_child_own_job(build_cmd).map(|(child, own)| {
                job = Some(own);
                child
            })
        } else {
            crate::process_job::spawn_child(build_cmd)
        };
        #[cfg(not(windows))]
        let spawn = crate::process_job::spawn_child(build_cmd);
        let mut child: Child = spawn.map_err(|e| ProviderError::Transport {
                message: format!(
                    "failed to spawn claude-bridge ({} {}): {e}",
                    node_bin.display(),
                    script_path.display()
                ),
                retryable: false,
            })?;

        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge stdin pipe unavailable".to_owned(),
            retryable: false,
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge stdout pipe unavailable".to_owned(),
            retryable: false,
        })?;
        let stderr = child.stderr.take();

        let child_arc = Arc::new(Mutex::new(Some(child)));
        let child_reap = Arc::clone(&child_arc);
        std::thread::spawn(move || {
            if let Some(stderr) = stderr {
                drain_claude_stderr(BufReader::new(stderr), |line, truncated| {
                    let suffix = if truncated { " [truncated]" } else { "" };
                    let safe = redact_claude_stderr_line(
                        line,
                        api_key.as_deref(),
                        oauth_token.as_deref(),
                    );
                    eprintln!("[claude-bridge {pid}] {safe}{suffix}");
                });
            }
            if let Some(mut c) = child_reap.lock().expect("child").take() {
                if let Ok(status) = c.wait() {
                    eprintln!("[claude-bridge {pid}] exited: {status}");
                }
            }
        });

        let child_kill = Arc::clone(&child_arc);
        let kill_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // 区分服务端主动结束与进程自行退出 / Tell a requested kill apart from a crash.
            eprintln!("[claude-bridge {pid}] kill requested");
            #[cfg(windows)]
            if let Some(job) = &job {
                // The reaper thread usually owns `Child`; confirm exit through the job.
                let _ = job.terminate(1);
                if !job.wait_until_empty(Duration::from_secs(2)) {
                    eprintln!("[claude-bridge {pid}] job still has processes after terminate");
                }
            } else {
                kill_process_tree(pid);
            }
            #[cfg(not(windows))]
            kill_process_tree(pid);
            if let Some(mut c) = child_kill.lock().expect("child").take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        });

        Ok(SpawnedClaudeBridge {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            kill: kill_fn,
        })
    }
}

/// Preserve local stderr diagnostics, including arbitrary Node loader errors.
/// Windows output need not be UTF-8. Drain every byte without constructing an
/// unbounded line or copying it into session events.
fn drain_claude_stderr(
    mut stderr: impl BufRead,
    mut emit: impl FnMut(&str, bool),
) {
    const LINE_BYTES: usize = 2000;
    let mut line = Vec::with_capacity(LINE_BYTES);
    let mut truncated = false;
    loop {
        let buf = match stderr.fill_buf() {
            Ok(buf) if !buf.is_empty() => buf,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        };
        let newline = buf.iter().position(|byte| *byte == b'\n');
        let end = newline.unwrap_or(buf.len());
        let keep = end.min(LINE_BYTES - line.len());
        line.extend_from_slice(&buf[..keep]);
        truncated |= keep < end;
        stderr.consume(end + usize::from(newline.is_some()));
        if newline.is_some() {
            emit(String::from_utf8_lossy(&line).trim_end(), truncated);
            line.clear();
            truncated = false;
        }
    }
    if !line.is_empty() || truncated {
        emit(String::from_utf8_lossy(&line).trim_end(), truncated);
    }
}

#[test]
fn claude_stderr_preserves_loader_errors_after_invalid_utf8_and_large_lines() {
    let mut stderr = vec![0xff; 200_000];
    stderr.extend_from_slice(b"\nUnexpected loader failure: synthetic fixture\r\nlast diagnostic");
    let mut captured = Vec::new();
    drain_claude_stderr(BufReader::with_capacity(257, &stderr[..]), |line, truncated| {
        captured.push((line.to_owned(), truncated));
    });
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0], ("�".repeat(2000), true));
    assert_eq!(captured[1], ("Unexpected loader failure: synthetic fixture".into(), false));
    assert_eq!(captured[2], ("last diagnostic".into(), false));
}

#[cfg(test)]
mod ui2_quota_tests {
 use super::*;
 #[test] fn ui2_quota_cache_whitelists_fields_and_retains_last_values(){
  let cache=Mutex::new(QuotaCache::default());
  update_quota_cache(&cache,&json!({"token":"SECRET","windows":[{"id":"five_hour","used_percent":35.0,"reset_at_ms":200,"observed_at_ms":100,"source":"claude:usage","token":"SECRET"}],"observed_at_ms":100,"stale":false}));
  assert!(!cache.lock().unwrap().reading.to_string().contains("SECRET"));
  update_quota_cache(&cache,&json!({"windows":[],"stale":true}));let v=&cache.lock().unwrap().reading;assert_eq!(v["windows"][0]["used_percent"],35.0);assert_eq!(v["observed_at_ms"],100);assert_eq!(v["stale"],true);
 }
 /// Ultra 20x 只有周额度：新的 claude:usage 快照没有 five_hour 时，旧的 five_hour 必须消失；限流事件仍按 id 合并。
 #[test] fn ultra_snapshot_without_five_hour_drops_stale_window(){
  let cache=Mutex::new(QuotaCache::default());
  update_quota_cache(&cache,&json!({"windows":[{"id":"five_hour","used_percent":35.0,"observed_at_ms":100,"source":"claude:usage"},{"id":"seven_day","used_percent":10.0,"observed_at_ms":100,"source":"claude:usage"}],"observed_at_ms":100,"stale":false}));
  update_quota_cache(&cache,&json!({"windows":[{"id":"seven_day","used_percent":12.0,"observed_at_ms":200,"source":"claude:usage"}],"observed_at_ms":200,"stale":false}));
  {let v=&cache.lock().unwrap().reading;let ids:Vec<&str>=v["windows"].as_array().unwrap().iter().map(|w|w["id"].as_str().unwrap()).collect();assert_eq!(ids,vec!["seven_day"]);}
  update_quota_cache(&cache,&json!({"windows":[{"id":"seven_day_opus","used_percent":5.0,"observed_at_ms":300,"source":"claude:rate_limit_event"}],"observed_at_ms":300,"stale":false}));
  let v=&cache.lock().unwrap().reading;assert_eq!(v["windows"].as_array().unwrap().len(),2);
 }
 /// 空闲会话进程缓存的旧读数不得盖掉新读数。
 #[test] fn superseded_turn_sample_does_not_replace_account_reading(){
   let cache=Mutex::new(QuotaCache::default());
   let w=|id:&str,used:f64,at:i64|json!({"id":id,"used_percent":used,"observed_at_ms":at,"source":"claude:usage"});
   apply_turn_sample(&cache,&json!({"windows":[w("five_hour",28.0,100),w("seven_day",53.0,100)],"observed_at_ms":100,"stale":false}));
   apply_turn_sample(&cache,&json!({"windows":[w("five_hour",21.0,200)],"observed_at_ms":200,"stale":false,"superseded":true}));
   let v=&cache.lock().unwrap().reading;assert_eq!(v["windows"].as_array().unwrap().len(),2);assert_eq!(v["windows"][0]["used_percent"],28.0);assert_eq!(v["windows"][1]["used_percent"],53.0);assert_eq!(v["observed_at_ms"],100);
  }
  #[test]
  fn account_promotes_newest_started_sample_in_either_reply_order() {
      let reading = |order: &str, observed: u64, values: &[(&str, f64)]| json!({
          "sample_order": order, "observed_at_ms": observed, "stale": false,
          "windows": values.iter().map(|(id, used)| json!({
              "id": id, "used_percent": used, "reset_at_ms": null, "observed_at_ms": observed, "source": "claude:usage"
          })).collect::<Vec<_>>()
      });
      // Separate bridges need not flag each other's samples as superseded.
      for old_replies_first in [true, false] {
          let old = reading("9999999999999999", if old_replies_first { 100 } else { 200 }, &[("five_hour", 21.0)]);
          let new = reading("10000000000000000", if old_replies_first { 200 } else { 100 }, &[("five_hour", 28.0), ("seven_day", 53.0)]);
          let replies = if old_replies_first { [&old, &new] } else { [&new, &old] };
          for promote in [update_quota_cache, apply_turn_sample] {
              let cache = Mutex::new(QuotaCache::default());
              for sample in replies { promote(&cache, sample); }
              let account = &cache.lock().unwrap().reading;
              assert_eq!(account["windows"], new["windows"]);
              assert_eq!(account["observed_at_ms"], new["observed_at_ms"]);
          }
      }
  }
  #[test] fn older_snapshot_does_not_replace_newer_reading(){
  let cache=Mutex::new(QuotaCache::default());
  let frame=|used:f64,at:i64,stale:bool|json!({"windows":[{"id":"five_hour","used_percent":used,"observed_at_ms":at,"source":"claude:usage"}],"observed_at_ms":at,"stale":stale});
  update_quota_cache(&cache,&frame(41.0,200,false));
  update_quota_cache(&cache,&frame(5.0,100,true));
  let v=&cache.lock().unwrap().reading;assert_eq!(v["windows"][0]["used_percent"],41.0);assert_eq!(v["observed_at_ms"],200);assert_eq!(v["stale"],false);
 }
 #[test]
 fn weekly_event_from_another_bridge_does_not_republish_its_old_five_hour_reading() {
     let usage = |id: &str, used: f64, at: i64| json!({
         "id": id, "used_percent": used, "observed_at_ms": at,
         "reset_at_ms": at + 18_000_000, "source": "claude:usage"
     });
     let frame = |at: i64, windows: Vec<Value>| json!({
         "sample_order": at.to_string(), "observed_at_ms": at, "stale": false, "windows": windows
     });
     let old = usage("five_hour", 35.0, 100);
     let new = usage("five_hour", 95.0, 200);
     let weekly = json!({
         "id": "seven_day", "used_percent": 13.0, "observed_at_ms": 300,
         "reset_at_ms": 600_000_300, "source": "claude:rate_limit_event"
     });
     // A running pre-update bridge may still bundle cached windows into a delta.
     for delta in [
         vec![weekly.clone()],
         vec![old.clone(), weekly.clone()],
         vec![usage("five_hour", 35.0, 300), weekly.clone()],
     ] {
         let cache = Mutex::new(QuotaCache::default());
         update_quota_cache(&cache, &frame(100, vec![old.clone()]));
         update_quota_cache(&cache, &frame(200, vec![new.clone(), usage("seven_day", 12.0, 200)]));
         update_quota_cache(&cache, &frame(300, delta));
         {
             let reading = &cache.lock().unwrap().reading;
             assert_eq!(reading["windows"], json!([new, weekly]));
             assert_eq!(reading["observed_at_ms"], 300);
             assert_eq!(reading["stale"], false);
         }
         // A later real usage response omitting five_hour still removes it.
         let full = usage("seven_day", 14.0, 400);
         let mut cached_event = weekly.clone();
         cached_event["id"] = json!("seven_day_opus");
         update_quota_cache(&cache, &frame(400, vec![cached_event, full.clone()]));
         assert_eq!(cache.lock().unwrap().reading["windows"], json!([full]));
     }
 }
}
struct QuotaCache {
    reading: Value,
    sample_order: Option<u128>,
}

impl Default for QuotaCache {
    fn default() -> Self {
        Self { reading: json!({"windows":[],"observed_at_ms":null,"stale":true}), sample_order: None }
    }
}

fn sample_order(value: &Value) -> Option<u128> {
    value["sample_order"].as_str()?.parse().ok()
}

fn apply_turn_sample(cache: &Mutex<QuotaCache>, value: &Value) {
    // A local superseded flag is only meaningful for legacy bridges without ordering.
    if value["stale"] == false && (sample_order(value).is_some() || value["superseded"] != true) {
        update_quota_cache(cache, value);
    }
}
fn update_quota_cache(cache: &Mutex<QuotaCache>, value: &Value) {
    let mut windows:Vec<Value>=value["windows"].as_array().into_iter().flatten().filter_map(|w|{
        let id=w["id"].as_str()?;
        if !matches!(id,"five_hour"|"seven_day"|"seven_day_opus"|"seven_day_sonnet"|"seven_day_oauth_apps"){return None;}
        let used=w["used_percent"].as_f64()?.clamp(0.0,100.0);
        Some(json!({"id":id,"used_percent":used,"reset_at_ms":w["reset_at_ms"].as_i64(),"observed_at_ms":w["observed_at_ms"].as_i64(),"source":if w["source"]=="claude:rate_limit_event"{"claude:rate_limit_event"}else{"claude:usage"}}))
    }).collect();
    // During hot handoff an older bridge may bundle its local cache with an
    // event. Each SDK projection stamps all windows of one update together.
    // Keep only that batch; on a mixed same-ms tie prefer the non-destructive delta.
    if windows.iter().any(|w| w["source"] == "claude:rate_limit_event") {
        let latest = windows.iter().filter_map(|w| w["observed_at_ms"].as_i64()).max();
        let is_latest = |w: &Value| w["observed_at_ms"].as_i64() == latest;
        let is_event = |w: &Value| w["source"] == "claude:rate_limit_event";
        let delta = windows.iter().any(|w| is_latest(w) && is_event(w));
        windows.retain(|w| is_latest(w) && is_event(w) == delta);
    }
    let mut cache = cache.lock().expect("quota");
    let order = sample_order(value);
    match (order, cache.sample_order) {
        (Some(new), Some(old)) if new < old => return,
        (None, Some(_)) => return, // An unstamped frame cannot displace an ordered reading.
        (None, None) => {
            // Compatibility for bridges without an order: compare observation times.
            let newest = |list: &[Value]| list.iter().filter_map(|w| w["observed_at_ms"].as_i64()).max();
            if matches!((newest(&windows), cache.reading["windows"].as_array().and_then(|a| newest(a))), (Some(new), Some(old)) if new < old) { return; }
        }
        _ => {}
    }
    if !windows.is_empty() { cache.sample_order = order; }
    let current = &mut cache.reading;
    if !windows.is_empty() {
        // claude:usage 是完整快照：整体替换旧窗口，套餐没有的窗口（如 Ultra 20x 无 5 小时）不残留；
        // rate_limit_event 只带单个窗口，继续按 id 合并。
        // A claude:usage update is a full snapshot (Ultra 20x has no five_hour); rate_limit_event stays a per-id merge.
        let snapshot=windows.iter().any(|w|w["source"]=="claude:usage");
        let mut merged:std::collections::BTreeMap<String,Value>=if snapshot {Default::default()} else {current["windows"].as_array().into_iter().flatten().filter_map(|w|Some((w["id"].as_str()?.to_owned(),w.clone()))).collect()};
        for w in windows {let id=w["id"].as_str().unwrap().to_owned();if merged.get(&id).is_none_or(|old|old["observed_at_ms"].as_i64()<=w["observed_at_ms"].as_i64()){merged.insert(id,w);}}
        current["windows"]=json!(merged.into_values().collect::<Vec<_>>());
        current["observed_at_ms"]=json!(value["observed_at_ms"].as_i64());
    }
    current["stale"]=json!(value["stale"].as_bool().unwrap_or(true));
}
enum BridgeOutputFrame {
    Event(Value),
    StdoutClosed(Option<String>),
}

type RpcResult = std::result::Result<Value, ProviderError>;

type TurnChannel = (u64, mpsc::UnboundedSender<BridgeOutputFrame>);

struct BridgeProcessClient {
    stdin: Mutex<Box<dyn Write + Send>>,
    pending_rpcs: Arc<Mutex<HashMap<String, oneshot::Sender<RpcResult>>>>,
    active_turn_tx: Arc<Mutex<Option<TurnChannel>>>,
    kill_fn: Arc<dyn Fn() + Send + Sync>,
    closed: Arc<AtomicBool>,
    req_seq: AtomicU64,
    // A planned detach closes the IPC attachment, never the keeper-owned process.
    detached: AtomicBool,
    terminated: Mutex<bool>,
}

impl BridgeProcessClient {
    fn start(spawned: SpawnedClaudeBridge, quota: Arc<Mutex<QuotaCache>>) -> Arc<Self> {
        Self::start_with_channel(spawned, quota, None, 1)
    }

    fn start_with_channel(spawned: SpawnedClaudeBridge, quota: Arc<Mutex<QuotaCache>>,
        channel: Option<TurnChannel>, next_rpc: u64) -> Arc<Self> {
        let pending_rpcs: Arc<Mutex<HashMap<String, oneshot::Sender<RpcResult>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_turn_tx: Arc<Mutex<Option<TurnChannel>>> = Arc::new(Mutex::new(channel));
        let closed = Arc::new(AtomicBool::new(false));

        let client = Arc::new(Self {
            stdin: Mutex::new(spawned.stdin),
            pending_rpcs: Arc::clone(&pending_rpcs),
            active_turn_tx: Arc::clone(&active_turn_tx),
            kill_fn: spawned.kill,
            closed: Arc::clone(&closed),
            detached: AtomicBool::new(false),
            req_seq: AtomicU64::new(next_rpc),
            terminated: Mutex::new(false),
        });

        let stdout = spawned.stdout;
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut eof_detail: Option<String> = None;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                                eprintln!("[claude-bridge] malformed stdout frame ({} bytes)", trimmed.len());
                            continue;
                        };
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        if msg_type == "response" {
                            if let Some(id) = val.get("id").and_then(Value::as_str) {
                                let tx = pending_rpcs.lock().expect("pending_rpcs").remove(id);
                                if let Some(tx) = tx {
                                    let ok =
                                        val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                                    if ok {
                                        let _ = tx.send(Ok(val
                                            .get("result")
                                            .cloned()
                                            .unwrap_or(Value::Null)));
                                    } else {
                                        let err = val.get("error").unwrap_or(&Value::Null);
                                        let code = err
                                            .get("code")
                                            .and_then(Value::as_str)
                                            .unwrap_or("BRIDGE_ERROR");
                                        let msg = err
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Bridge RPC failed");
                                        let mapped = if code == "KEEPALIVE_PREFIX_CHANGED" {
                                            ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() }
                                        } else if code == "REWIND_UNAVAILABLE" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: format!("rewind_to: {msg}"),
                                            }
                                        } else if code == "NO_TRANSPORT_AVAILABLE" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: format!("claude_bridge: {msg}"),
                                            }
                                        } else if code == "UNSAFE_REWIND_ANCHOR" {
                                            ProviderError::Protocol {
                                                message: format!("[{code}] {msg}"),
                                            }
                                        } else {
                                            classify_claude_error(&format!("[{code}] {msg}"), false)
                                        };
                                        let _ = tx.send(Err(mapped));
                                    }
                                }
                            }
                        } else if msg_type == "event" && val["event"]=="quota" {
                            update_quota_cache(&quota,&val["data"]);
                        } else if msg_type == "event" {
                            if let Some((_, tx)) =
                                active_turn_tx.lock().expect("active_turn_tx").as_ref()
                            {
                                let _ = tx.send(BridgeOutputFrame::Event(val));
                                } else {
                                    eprintln!("[claude-bridge] event outside active turn: {}", val["event"]);
                            }
                        }
                    }
                    Err(e) => {
                        eof_detail = Some(format!("claude-bridge stdout read error: {e}"));
                        break;
                    }
                }
            }
            closed.store(true, Ordering::Release);
            let pending: Vec<_> = pending_rpcs.lock().expect("pending_rpcs").drain().collect();
            for (_, tx) in pending {
                let _ = tx.send(Err(ProviderError::Transport {
                    message: eof_detail
                        .clone()
                        .unwrap_or_else(|| "claude-bridge exited before RPC response".to_owned()),
                    retryable: true,
                }));
            }
            if let Some((_, tx)) = active_turn_tx.lock().expect("active_turn_tx").take() {
                let _ = tx.send(BridgeOutputFrame::StdoutClosed(eof_detail));
            }
        });

        client
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn install_turn_channel(
        &self,
    ) -> Result<(u64, mpsc::UnboundedReceiver<BridgeOutputFrame>), ProviderError> {
        let mut slot = self.active_turn_tx.lock().expect("active_turn_tx");
        if slot.is_some() {
            return Err(ProviderError::Protocol {
                message: "claude-bridge still has an active turn channel".to_owned(),
            });
        }
        let owner = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        *slot = Some((owner, tx));
        Ok((owner, rx))
    }

    fn clear_turn_channel(&self, owner: u64) {
        let mut slot = self.active_turn_tx.lock().expect("active_turn_tx");
        if slot.as_ref().is_some_and(|(id, _)| *id == owner) {
            *slot = None;
        }
    }

    fn contract() -> &'static Value {
        static CONTRACT: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        CONTRACT.get_or_init(|| serde_json::from_str(include_str!("../../../bridge/claude/protocol.json"))
            .expect("Claude bridge contract"))
    }

    fn protocol_version() -> &'static str {
        Self::contract()["version"].as_str().expect("protocol version")
    }

    fn check_protocol(result: Value) -> Result<Value, ProviderError> {
        // Legacy injected runners predate version negotiation.
        if let Some(version) = result.get("protocol_version") {
            if version.as_str() != Some(Self::protocol_version()) {
                return Err(ProviderError::Protocol { message: format!("Claude bridge protocol mismatch: expected {}, received {version}", Self::protocol_version()) });
            }
        }
        Ok(result)
    }

    async fn call_rpc(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ProviderError> {
        if self.is_closed() {
            return Err(ProviderError::Transport {
                message: "claude-bridge process is already closed".to_owned(),
                retryable: true,
            });
        }
        if !Self::contract()["operations"].as_array().unwrap().iter().any(|name| name == op) {
            return Err(ProviderError::Protocol { message: format!("Unknown Claude bridge operation: {op}") });
        }
        let id = format!("req-{}", self.req_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending_rpcs
            .lock()
            .expect("pending_rpcs")
            .insert(id.clone(), tx);

        let frame = format!(
            "{}\n",
            json!({
                "id": id,
                "op": op,
                "protocol_version": Self::protocol_version(),
                "params": params,
            })
        );
        let write_res = {
            let mut w = self.stdin.lock().expect("stdin");
            w.write_all(frame.as_bytes()).and_then(|_| w.flush())
        };
        if let Err(e) = write_res {
            self.pending_rpcs.lock().expect("pending_rpcs").remove(&id);
            return Err(ProviderError::Transport {
                message: format!("failed to write RPC {op} to claude-bridge: {e}"),
                retryable: true,
            });
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) if op == "initialize" => res.and_then(Self::check_protocol),
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ProviderError::Transport {
                message: format!("claude-bridge closed while awaiting {op}"),
                retryable: true,
            }),
            Err(_) => {
                self.pending_rpcs.lock().expect("pending_rpcs").remove(&id);
                Err(ProviderError::Transport {
                    message: format!("claude-bridge RPC {op} timed out after {:?}", timeout),
                    retryable: true,
                })
            }
        }
    }

    fn kill(&self) {
        self.closed.store(true, Ordering::Release);
        // A second caller must wait for the first kill-and-reap, not just its start.
        let mut terminated = self.terminated.lock().expect("process termination");
        if !*terminated && !self.detached.load(Ordering::Acquire) {
            (self.kill_fn)();
            *terminated = true;
        }
    }
}

#[test]
fn bridge_contract_and_truncation() {
    let contract: Value = serde_json::from_str(include_str!("../../../bridge/claude/protocol.json")).unwrap();
    let node = include_str!("../../../bridge/claude/main.mjs");
    let ops: Vec<_> = node.lines().filter_map(|l| l.trim().strip_prefix("case '")?.split_once("':").map(|p|p.0)).collect();
    assert_eq!(json!(ops), contract["operations"]);
    assert!(matches!(BridgeProcessClient::check_protocol(json!({"protocol_version":"wrong"})), Err(ProviderError::Protocol { .. })));
    let mut parser = ClaudeStreamParser::new().with_defer_finished(true);
    parser.feed_value(&json!({"type":"result","subtype":"success","stop_reason":"max_tokens"}));
    parser.feed_value(&json!({"type":"event","event":"turn_completed","data":{"is_error":false}}));
    let events = parser.flush_on_idle();
    assert!(events.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished {finish_reason, native_finish_reason: Some(raw)})) if finish_reason == "length" && raw == "max_tokens")));
}

impl Drop for BridgeProcessClient {
    fn drop(&mut self) {
        self.kill();
    }
}

// Owns the installed channel until the background turn task takes over. Dropping
// run_turn while send_turn is awaiting its response must also stop the query: the
// request may already have been accepted, even though its acknowledgement is lost.
struct StartingClaudeTurn {
    client: Arc<BridgeProcessClient>,
    channel_owner: u64,
    tool_cancel: CancellationToken,
    armed: bool,
}

impl Drop for StartingClaudeTurn {
    fn drop(&mut self) {
        if self.armed {
            self.tool_cancel.cancel();
            self.client.kill();
            self.client.clear_turn_channel(self.channel_owner);
        }
    }
}

struct McpBundle {
    mcp_servers: Value,
    mcp_config_path: PathBuf,
}

fn build_mcp_bundle(
    session_id: &str,
    config: &ClaudeBridgeConfig,
    mcp_env: Option<&ClaudeMcpSessionEnv>,
    mcp_config_slot: &mut Option<PathBuf>,
) -> Result<Option<McpBundle>, ProviderError> {
    let Some(mcp) = mcp_env else {
        return Ok(None);
    };
    let Some(script) = config.mcp_server_script.as_deref() else {
        return Ok(None);
    };
    let node_bin = resolve_node_bin(config.node_bin.as_deref());
    let cleaned_script = harness_process::path_for_node(script);
    let node_bin = harness_process::path_for_node(&node_bin);
    let mut mcp_servers = json!({
        "harness": {
            "command": node_bin.to_string_lossy(),
            "args": [cleaned_script.to_string_lossy()],
            "alwaysLoad": true,
            "env": {
                "HARNESS_MCP_ENDPOINT": mcp.endpoint,
                "HARNESS_MCP_TOKEN": mcp.token,
                "HARNESS_MCP_BUILTINS_ONLY": "true",
                "HARNESS_READONLY": mcp.readonly.to_string(),
                "HARNESS_DISABLE_SUBAGENT": mcp.disable_subagent.to_string(),
                "HARNESS_SESSION_LOGS": mcp.allow_session_logs.to_string(),
                "HARNESS_BROWSER_ENABLED": (!mcp.disable_browser).to_string(),
            }
        }
    });
    if let Some(id) = &mcp.catalog_id {
        mcp_servers["harness"]["env"]["HARNESS_MCP_CATALOG"] = json!(id);
    }
    // Claude adds mcp__<server>__ itself. Give it an unqualified tools/list for each
    // logical server, using the same pinned catalog and permission-gated loopback.
    if let Some(id) = mcp.catalog_id.as_ref().filter(|_| !mcp.readonly) {
        let base = mcp_servers["harness"].clone();
        for name in &mcp.catalog_tools {
            let Some((server, _)) = harness_tools::mcp::parse_mcp_tool_name(name) else { continue };
            if server == "harness" || mcp_servers.get(server).is_some() {
                continue;
            }
            let mut scoped = base.clone();
            scoped["env"]["HARNESS_MCP_CATALOG"] = json!(id);
            scoped["env"]["HARNESS_MCP_SERVER"] = json!(server);
            mcp_servers[server] = scoped;
        }
    }
    let cfg_path = std::env::temp_dir().join(format!(
        "harness-claude-mcp-{}-{}.json",
        std::process::id(),
        sanitize_path_token(session_id)
    ));
    let payload = serde_json::to_string_pretty(&json!({ "mcpServers": mcp_servers }))
        .map_err(|e| ProviderError::Protocol {
            message: format!("serialize claude mcp config failed: {e}"),
        })?;
    std::fs::write(&cfg_path, payload).map_err(|e| ProviderError::Transport {
        message: format!("write claude mcp config {} failed: {e}", cfg_path.display()),
        retryable: false,
    })?;
    *mcp_config_slot = Some(cfg_path.clone());
    Ok(Some(McpBundle {
        mcp_servers,
        mcp_config_path: cfg_path,
    }))
}

struct PendingRewind {
    native_session_id: String,
    resume_session_at: String,
    system_squash: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ClaudeCacheBaseline {
    pub native_id: String,
    pub channel: ClaudeChannel,
    recipe: CacheRecipe,
}

// Whitelist what can reach durable storage. Env, prompts, tools and RPC params
// never pass this boundary; only hashes and scalar reconstruction inputs do.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct CacheRecipe {
    model: String,
    effort: Option<String>,
    max_thinking_tokens: Option<u64>,
    ttl: Option<String>,
    servers: Vec<CacheServer>,
    system_digest: String,
    options_digest: String,
    mcp_digest: Option<String>,
    transcript_digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CacheServer {
    name: String,
    always_load: bool,
}

pub const CACHE_PREFIX_CHANGED: &str = "cache_prefix_changed";

struct ClaudeSessionEntry {
    cache_baseline: Mutex<Option<ClaudeCacheBaseline>>,
    state: tokio::sync::Mutex<ClaudeSessionState>,
    // Readable even while a turn holds the async state lock during RPC startup.
    tail_strip_guard: Mutex<TailStripGuard>,
}

impl ClaudeSessionEntry {
    fn apply_capabilities(&self, mut caps: RequestCapabilities) -> RequestCapabilities {
        if self.tail_strip_guard.lock().expect("tail_strip_guard").is_degraded() {
            caps.can_tail_strip_thinking = false;
            caps.thinking_counts_in_later_input = true;
        }
        caps
    }
}

struct ClaudeSessionState {
    model_id: String,
    thinking: ThinkingLevel,
    workspace_root: String,
    system_layers: Vec<String>,
    claude_session_id: Option<String>,
    safe_rewind_anchors: Vec<String>,
    last_safe_rewind_anchor: Option<String>,
    last_assistant_uuid: Option<String>,
    pending_rewind: Option<PendingRewind>,
    start_gate: Arc<tokio::sync::Mutex<()>>,
    pending_warnings: Vec<ClaudeSelfCheckWarning>,
    emitted_startup_warnings: bool,
    process: Option<Arc<BridgeProcessClient>>,
    process_channel: ClaudeChannel,
    // Set only on adoption; never pushed into a hot handoff manifest.
    adopted_bridge: Option<AdoptedBridge>,
    process_selfcheck: Option<ClaudeSelfCheckReport>,
    mcp_config_file: Option<PathBuf>,
}

#[derive(Default)]
struct AdoptedBridge {
    // Compatibility with the protocol-6 bridge already deployed: status has no
    // readiness field. Observe SDK task evidence on the remaining stream.
    sdk_work: HashMap<String, LegacySdkWork>,
}

#[derive(Default)]
struct LegacySdkWork {
    tasks: HashSet<String>,
    untracked_agents: bool,
    observed_snapshot: bool,
}

impl AdoptedBridge {
    fn observe(&mut self, frame: &Value) {
        if frame["event"] != "stream_message" {
            return;
        }
        let msg = &frame["data"];
        let Some(native) = msg["session_id"].as_str() else { return };
        let work = self.sdk_work.entry(native.to_owned()).or_default();
        match (msg["type"].as_str(), msg["subtype"].as_str()) {
            (Some("system"), Some("background_tasks_changed")) => {
                if let Some(tasks) = msg["tasks"].as_array() {
                    work.tasks = tasks.iter().filter_map(|task| task["task_id"].as_str().map(str::to_owned)).collect();
                    work.observed_snapshot = true;
                    work.untracked_agents = false;
                }
            }
            (Some("system"), Some("task_started" | "task_updated")) => {
                if let Some(id) = msg["task_id"].as_str().filter(|_| {
                    (msg["subtype"] == "task_started" && msg["is_backgrounded"].as_bool() != Some(false)) ||
                    msg["patch"]["is_backgrounded"] == true
                }) {
                    work.tasks.insert(id.to_owned());
                }
            }
            (Some("system"), Some("task_notification")) => {
                if let Some(id) = msg["task_id"].as_str() {
                    work.tasks.remove(id);
                }
            }
            (Some("result"), _) if !work.observed_snapshot => {
                let stats = &msg["subagent_stats"];
                let background = stats["started_in_background"].as_u64().unwrap_or(0);
                // Aggregate completion counts mix foreground and background agents,
                // so only the whole population being settled proves this is clear.
                let settled = ["completed", "failed"].into_iter()
                    .filter_map(|key| stats[key].as_u64()).sum::<u64>() +
                    ["parent", "user", "system"].into_iter()
                    .filter_map(|key| stats["killed"][key].as_u64()).sum::<u64>();
                if background > 0 && settled < stats["spawned"].as_u64().unwrap_or(background) {
                    work.untracked_agents = true;
                }
            }
            _ => {}
        }
    }

    fn legacy_ready(&self, status: &Value) -> bool {
        status["state"] == "Idle" &&
            self.sdk_work.values().all(|work| work.tasks.is_empty() && !work.untracked_agents) &&
            ["requests", "open_tools"].into_iter()
                .all(|key| status["pending"][key].as_array().is_some_and(Vec::is_empty))
    }
}

#[cfg(test)]
#[test]
fn adopted_legacy_bridge_requires_terminal_sdk_work() {
    let mut bridge = AdoptedBridge::default();
    let status = json!({"state":"Idle", "pending":{"requests":[], "open_tools":[]}});
    let frame = |sid:&str, mut data:Value| {
        data["session_id"] = json!(sid);
        json!({"event":"stream_message", "data":data})
    };
    assert!(bridge.legacy_ready(&status));
    assert!(!bridge.legacy_ready(&json!({"state":"Idle", "pending":{"requests":["ongoing"],"open_tools":[]}})));
    bridge.observe(&frame("old-window", json!({"type":"result","subagent_stats":{
        "started_in_background":1,"spawned":2,"completed":1}})));
    bridge.observe(&frame("new-window", json!({"type":"system","subtype":"background_tasks_changed","tasks":[]})));
    assert!(!bridge.legacy_ready(&status), "another window cannot clear unfinished old tasks");
    bridge.observe(&frame("old-window", json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"one"}]})));
    assert!(!bridge.legacy_ready(&status));
    bridge.observe(&frame("old-window", json!({"type":"system","subtype":"task_notification","task_id":"one"})));
    assert!(bridge.legacy_ready(&status));
}

impl ClaudeSessionState {
    fn cleanup_process_and_files(&mut self) {
        self.adopted_bridge = None;
        // Only the live observation cache is reset; a reserved transcript anchor survives.
        self.safe_rewind_anchors.clear();
        self.last_safe_rewind_anchor = None;
        if let Some(proc_client) = self.process.take() {
            if proc_client.detached.load(Ordering::Acquire) {
                // The running SDK still references this file. Its adopter becomes the cleanup owner.
                self.mcp_config_file.take();
                return;
            }
            proc_client.kill();
        }
        if let Some(p) = self.mcp_config_file.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Drop for ClaudeSessionState {
    fn drop(&mut self) {
        self.cleanup_process_and_files();
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ClaudeRunningBatch {
    pub session_id: String,
    pub run_id: String,
    channel: ClaudeChannel,
    model_id: String,
    system_layers: Vec<String>,
    workspace_root: String,
    thinking: ThinkingLevel,
    selfcheck: ClaudeSelfCheckReport,
    safe_rewind_anchors: Vec<String>,
    last_safe_rewind_anchor: Option<String>,
    last_assistant_uuid: Option<String>,
    tail_guard: TailStripGuard,
    mcp_file: Option<PathBuf>,
    next_rpc: u64,
    parser: ClaudeStreamParser,
    capture_cache_baseline: bool,
    strip_for_turn: bool,
}

/// Readiness reservation. Dropping it disconnects this brain, never kills the retained SDK.
pub struct PreparedClaudeBatch {
    transport: SpawnedClaudeBridge,
    pub tool_cancel: CancellationToken,
}

impl ClaudeRunningBatch {
    pub fn native_session_id(&self) -> Option<&str> { self.parser.claude_session_id() }
}

#[derive(Clone)]
struct ActiveClaudeTurnControl {
    parked: Arc<tokio::sync::watch::Sender<Option<u64>>>,
    run_id: String,
    cancel_tx: mpsc::UnboundedSender<()>,
    cancel_started: Arc<AtomicBool>,
    done: Arc<Notify>,
    finished: Arc<AtomicBool>,
    process: Option<Arc<BridgeProcessClient>>,
    tool_cancel: CancellationToken,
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

/// Claude 官方订阅桥接 Rust 控制器 / Official Claude subscription bridge controller.
pub struct ClaudeBridge {
    config: ClaudeBridgeConfig,
    channel: Arc<Mutex<ClaudeChannel>>,
    runner: Arc<dyn ClaudeBridgeRunner>,
    startup_selfcheck: Arc<Mutex<Option<ClaudeSelfCheckReport>>>,
    quota: Arc<Mutex<QuotaCache>>,
    interactive_quota: Arc<Mutex<QuotaCache>>,
    usage_refreshing: Arc<AtomicBool>,
    capabilities: Arc<Mutex<RequestCapabilities>>,
    sessions: Arc<Mutex<HashMap<String, Arc<ClaudeSessionEntry>>>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveClaudeTurnControl>>>,
    closing: Mutex<tokio::task::JoinSet<()>>,
    /// Per-session close tasks still stopping a keeper-owned bridge. The keeper
    /// names it session:<id>, so a fresh spawn must wait for the old one to go.
    closing_by_session: Arc<Mutex<HashMap<String, Vec<tokio::sync::watch::Receiver<()>>>>>,
}

impl ClaudeBridge {
    pub fn new(config: ClaudeBridgeConfig) -> Self {
        Self::with_runner(config, Arc::new(SystemClaudeBridgeRunner))
    }

    pub fn with_runner(config: ClaudeBridgeConfig, runner: Arc<dyn ClaudeBridgeRunner>) -> Self {
        let mut caps = RequestCapabilities::claude_subscription();
        if !config.enable_thinking_tail_strip {
            caps.can_tail_strip_thinking = false;
            caps.thinking_counts_in_later_input = true;
        }
        Self {
            config,
            channel: Default::default(),
            runner,
            startup_selfcheck: Arc::new(Mutex::new(None)),
            quota: Arc::default(),
            interactive_quota: Arc::default(),
            usage_refreshing: Arc::new(AtomicBool::new(false)),
            capabilities: Arc::new(Mutex::new(caps)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            closing: Mutex::new(tokio::task::JoinSet::new()),
            closing_by_session: Arc::default(),
        }
    }

    fn channel_quota(&self, channel: ClaudeChannel) -> &Arc<Mutex<QuotaCache>> {
        if channel == ClaudeChannel::InteractiveCli { &self.interactive_quota } else { &self.quota }
    }
    pub fn cached_usage(&self)->Value {self.channel_quota(self.channel()).lock().expect("quota").reading.clone()}
    /// A single uncached account sample, using only an existing session's bridge.
    /// This off-path sampler never holds session state while querying the bridge.
    pub async fn sample_turn_quota(&self, session_id: &str, run_id: &str) -> Option<Value> {
        let entry = self.sessions.lock().expect("sessions").get(session_id)?.clone();
        let channel = self.channel();
        let process = {
            let state = tokio::time::timeout(Duration::from_millis(100), entry.state.lock()).await.ok()?;
            if state.process_channel != channel { return None; }
            state.process.clone()?
        };
        let value = process.call_rpc("usage", json!({"fresh": true, "run_id": run_id}), Duration::from_secs(2)).await.ok()?;
        apply_turn_sample(self.channel_quota(channel), &value);
        Some(value)
    }

    pub async fn refresh_usage(&self) {
        let entries:Vec<_>=self.sessions.lock().expect("sessions").values().cloned().collect();
        let channel = self.channel();
        let quota = self.channel_quota(channel);
        let process=entries.into_iter().find_map(|entry|entry.state.try_lock().ok().filter(|g|g.process_channel==channel).and_then(|g|g.process.clone()).filter(|p|!p.is_closed()));
        if let Some(p)=process {
            match p.call_rpc("usage",json!({}),Duration::from_secs(2)).await {
                Ok(value)=>update_quota_cache(quota,&value),
                Err(_)=>quota.lock().expect("quota").reading["stale"]=json!(true),
            }
        } else {quota.lock().expect("quota").reading["stale"]=json!(true);}
    }
    /// 后台刷新额度缓存，同一时刻只跑一个；调用方立即读 `cached_usage`，不等桥接回包。
    /// Single-flight background refresh of the quota cache. Callers read `cached_usage`
    /// right away instead of waiting up to the bridge RPC timeout on the request path.
    pub fn request_usage_refresh(self: &Arc<Self>) {
        struct Clear(Arc<AtomicBool>);
        impl Drop for Clear {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.usage_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let clear = Clear(Arc::clone(&self.usage_refreshing));
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _clear = clear;
            this.refresh_usage().await;
        });
    }
    pub fn config(&self) -> &ClaudeBridgeConfig {
        &self.config
    }

    pub fn check_dependencies(&self) -> Option<String> {
        if self.channel() == ClaudeChannel::InteractiveCli { None } else { check_bridge_dependencies(self.config.bridge_script.as_deref()) }
    }

    pub fn capabilities(&self) -> RequestCapabilities {
        self.capabilities.lock().expect("capabilities").clone()
    }

    /// Effective request capabilities for one session, overlaid on the startup self-check.
    pub fn session_capabilities(&self, session_id: &str) -> RequestCapabilities {
        let caps = self.capabilities();
        let sessions = self.sessions.lock().expect("sessions");
        match sessions.get(session_id) {
            Some(entry) => entry.apply_capabilities(caps),
            None => caps,
        }
    }

    pub fn cached_self_check(&self) -> Option<ClaudeSelfCheckReport> {
        self.startup_selfcheck.lock().expect("startup_selfcheck").clone()
    }

    fn record_selfcheck(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        *self.capabilities.lock().expect("capabilities") = report.capabilities.clone();
        *self.startup_selfcheck.lock().expect("startup_selfcheck") = Some(report.clone());
        report
    }

    pub fn apply_self_check_report(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        self.record_selfcheck(report)
    }

    pub fn channel(&self) -> ClaudeChannel {
        *self.channel.lock().expect("Claude channel")
    }

    pub fn set_channel(&self, next: ClaudeChannel) {
        let mut channel = self.channel.lock().expect("Claude channel");
        if *channel != next {
            *channel = next;
            *self.startup_selfcheck.lock().expect("startup_selfcheck") = None;
            let mut caps = RequestCapabilities::claude_subscription();
            if next == ClaudeChannel::InteractiveCli { caps.supports_vision = false; }
            caps.rewind_available = false;
            caps.can_tail_strip_thinking = false;
            *self.capabilities.lock().expect("capabilities") = caps;
        }
    }

    fn build_spawn_env(&self, channel: ClaudeChannel) -> Vec<(String, String)> {
        let mut env = self.config.extra_env.clone();
        if let Some(dir) = self.config.claude_config_dir.as_deref().filter(|_| channel != ClaudeChannel::InteractiveCli) {
            env.push((
                "CLAUDE_CONFIG_DIR".to_owned(),
                dir.to_string_lossy().into_owned(),
            ));
        }
        env.retain(|(key, _)| !key.eq_ignore_ascii_case("HARNESS_CLAUDE_CHANNEL") &&
            (channel != ClaudeChannel::SdkHarness || !key.eq_ignore_ascii_case("CLAUDE_CODE_ENTRYPOINT")));
        env.push(("HARNESS_CLAUDE_CHANNEL".to_owned(), channel.as_str().to_owned()));
        if channel == ClaudeChannel::SdkHarness {
            env.push(("CLAUDE_CODE_ENTRYPOINT".to_owned(), "harness".to_owned()));
        }
        env
    }

    /// 启动时自检：探测 SDK 与 CLI 可用性及 `resumeSessionAt` 支持度；失败时明确记录退化原因，绝不静默。
    pub fn startup_self_check(&self) -> BoxFuture<ClaudeSelfCheckReport> {
        let channel_guard = self.channel.lock().expect("Claude channel");
        if let Some(cached) = self.cached_self_check() {
            return Box::pin(async move { cached });
        }
        let channel = *channel_guard;
        drop(channel_guard);
        let selected = Arc::clone(&self.channel);
        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let env_vars = self.build_spawn_env(channel);
        let selfcheck_arc = Arc::clone(&self.startup_selfcheck);
        let caps_arc = Arc::clone(&self.capabilities);
        let quota=Arc::clone(self.channel_quota(channel));

        Box::pin(async move {
            let node_bin = resolve_node_bin(config.node_bin.as_deref());
            let spawn_res = match config.bridge_script.as_deref() {
                Some(script) => runner.spawn(&node_bin, script, &cwd, &env_vars),
                None => Err(ProviderError::Protocol {
                    message: "claude-bridge script (bridge/claude/main.mjs) not found".to_owned(),
                }),
            };
            let report = match spawn_res {
                Err(e) => ClaudeSelfCheckReport::degraded(e.to_string()),
                Ok(sp) => {
                    let client = BridgeProcessClient::start(sp,quota.clone());
                    let mut init_params = json!({
                        "cwd": harness_process::path_for_node(&cwd).to_string_lossy(),
                        "enable_thinking_tail_strip": config.enable_thinking_tail_strip,
                    });
                    if let Some(ref exe) = config.cli_executable {
                        init_params["cli_executable"] = json!(harness_process::path_for_node(exe).to_string_lossy());
                    }
                    let rep = match client.call_rpc("initialize", init_params, config.init_timeout).await {
                        Ok(res) => parse_selfcheck_from_init_result(&res, config.enable_thinking_tail_strip),
                        Err(e) => ClaudeSelfCheckReport::degraded(format!("initialize self-check failed: {e}")),
                    };
                    let _ = client
                        .call_rpc("shutdown", json!({ "reason": "selfcheck_probe" }), config.shutdown_timeout)
                        .await;
                    client.kill();
                    rep
                }
            };
            if *selected.lock().expect("Claude channel") == channel {
                *caps_arc.lock().expect("capabilities") = report.capabilities.clone();
                *selfcheck_arc.lock().expect("startup_selfcheck") = Some(report.clone());
            }
            report
        })
    }

    pub fn claude_session_id(&self, session_id: &str) -> Option<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()?
        };
        entry.state.try_lock().ok().and_then(|g| g.claude_session_id.clone())
    }

    pub fn session_safe_rewind_anchor(&self, session_id: &str) -> Option<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()?
        };
        entry
            .state
            .try_lock()
            .ok()
            .filter(|g| g.process.as_ref().is_some_and(|p| !p.is_closed()))
            .and_then(|g| g.last_safe_rewind_anchor.clone())
    }

    pub fn session_observed_anchors(&self, session_id: &str) -> Vec<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()
        };
        let Some(entry) = entry else {
            return Vec::new();
        };
        entry
            .state
            .try_lock()
            .ok()
            .filter(|g| g.process.as_ref().is_some_and(|p| !p.is_closed()))
            .map(|g| g.safe_rewind_anchors.clone())
            .unwrap_or_default()
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| !c.finished.load(Ordering::Acquire))
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| c.cancel_started.load(Ordering::Acquire))
    }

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

    /// 运行中向活跃会话发送 Steer 插话 / Send mid-turn steer message to active Claude session.
    pub fn signal_session_steer(
        &self,
        session_id: &str,
        text: impl Into<String>,
    ) -> BoxFuture<Result<bool, ProviderError>> {
        let text = text.into();
        let proc_client = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns
                .get(session_id)
                .filter(|c| !c.finished.load(Ordering::Acquire))
                .and_then(|c| c.process.clone())
        };
        let rpc_timeout = self.config.rpc_timeout;
        Box::pin(async move {
            let Some(client) = proc_client else {
                return Ok(false);
            };
            let res = client
                .call_rpc("steer", json!({ "content": text }), rpc_timeout)
                .await?;
            Ok(res
                .get("queued")
                .or_else(|| res.get("steered"))
                .and_then(Value::as_bool)
                .unwrap_or(false))
        })
    }

    /// Legacy in-memory command API. Runtime checkpoints use explicit turn options instead.
    pub fn prepare_rewind(
        &self,
        session_id: &str,
        anchor_uuid: Option<&str>,
        system_squash: &str,
    ) -> Result<String, ProviderError> {
        self.observed_rewind(session_id, anchor_uuid, system_squash, true)
    }

    /// Validate membership of an already sealed anchor in the current native transcript.
    /// The caller is responsible for obtaining the anchor from this session's sealed checkpoints.
    pub fn validate_transcript_rewind(&self, native: &str, cwd: &Path, anchor: &str) -> Result<(), ProviderError> {
        let unsafe_anchor = |reason: &str| ProviderError::Protocol {
            message: format!("UNSAFE_REWIND_ANCHOR: {reason}"),
        };
        let path = resolve_claude_transcript_path(native, cwd, self.rewind_config_dir())
            .ok_or_else(|| unsafe_anchor("no transcript path for the current Claude session"))?;
        let file = std::fs::File::open(path)
            .map_err(|err| unsafe_anchor(&format!("cannot open the current Claude transcript: {err}")))?;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|err| unsafe_anchor(&format!("cannot read the current Claude transcript: {err}")))?;
            let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
            if row["uuid"].as_str() != Some(anchor) || anchor.is_empty()
                || row["type"] != "assistant" || row["isSidechain"] == true
                || (!row["sessionId"].is_null() && row["sessionId"] != native)
            {
                continue;
            }
            if row["message"]["content"].as_array().is_some_and(|content| {
                content.iter().any(|block| block["type"].as_str().is_some_and(|kind|
                    !matches!(kind, "thinking" | "redacted_thinking")))
                    && !content.iter().any(|block| block["type"] == "tool_use")
            }) {
                return Ok(());
            }
        }
        Err(unsafe_anchor("checkpoint UUID is not in the current Claude transcript"))
    }

    fn rewind_config_dir(&self) -> Option<&Path> {
        self.config.effective_claude_config_dir()
    }

    /// For callers with a live session entry; durable callers use validate_transcript_rewind.
    pub fn validate_rewind(&self, session_id: &str, anchor: &str) -> Result<String, ProviderError> {
        self.observed_rewind(session_id, Some(anchor), "", false)
    }

    fn observed_rewind(&self, session_id: &str, anchor_uuid: Option<&str>, system_squash: &str, schedule: bool) -> Result<String, ProviderError> {
        let caps = self.capabilities();
        if !caps.rewind_available {
            let reason = self
                .cached_self_check()
                .and_then(|r| r.error)
                .unwrap_or_else(|| {
                    "rewind_available=false (degraded to window-handoff only)".to_owned()
                });
            return Err(ProviderError::CapabilityUnsupported {
                capability: format!("rewind_to: {reason}"),
            });
        }
        let entry = self.sessions.lock().expect("sessions").get(session_id).cloned()
            .ok_or_else(|| ProviderError::Protocol {
                message: format!("UNSAFE_REWIND_ANCHOR: no native session reference for {session_id}"),
            })?;
        let mut g = entry.state.try_lock().map_err(|_| ProviderError::Protocol {
            message: format!("claude session {session_id} is busy; cannot schedule rewind during active turn"),
        })?;
        let gate = g.start_gate.clone();
        let _idle = gate.try_lock().map_err(|_| ProviderError::Protocol {
            message: format!("claude session {session_id} is starting; cannot schedule rewind"),
        })?;
        let target_uuid = anchor_uuid.filter(|s| !s.trim().is_empty())
            .or(g.last_safe_rewind_anchor.as_deref())
            .ok_or_else(|| ProviderError::Protocol {
                message: "UNSAFE_REWIND_ANCHOR: no checkpoint UUID supplied or observed".to_owned(),
            })?.to_owned();
        let native = g.claude_session_id.as_deref().ok_or_else(|| ProviderError::Protocol {
            message: "UNSAFE_REWIND_ANCHOR: no current native Claude session".to_owned(),
        })?;
        // This legacy API has no sealed-checkpoint store; require tool-closed observation
        // for provenance, but not a live process. The runtime passes sealed anchors in options.
        if !g.safe_rewind_anchors.contains(&target_uuid) {
            return Err(ProviderError::Protocol { message: "UNSAFE_REWIND_ANCHOR: no tool-closed checkpoint provenance".to_owned() });
        }
        self.validate_transcript_rewind(native, Path::new(&g.workspace_root), &target_uuid)?;
        let squash = if system_squash.trim().is_empty() {
            None
        } else {
            Some(system_squash.to_owned())
        };
        if schedule {
            g.pending_rewind = Some(PendingRewind {
                native_session_id: native.to_owned(),
                resume_session_at: target_uuid.clone(),
                system_squash: squash,
            });
        }
        Ok(target_uuid)
    }

    fn ensure_session_entry(
        &self,
        session_id: &str,
        model_id: &str,
        workspace_root: &str,
        system_layers: &[String],
    ) -> Arc<ClaudeSessionEntry> {
        let mut map = self.sessions.lock().expect("sessions");
        let entry = map
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                Arc::new(ClaudeSessionEntry {
                    state: tokio::sync::Mutex::new(ClaudeSessionState {
                        model_id: model_id.to_owned(),
                        thinking: ThinkingLevel::Medium,
                        workspace_root: workspace_root.to_owned(),
                        system_layers: system_layers.to_vec(),
                        claude_session_id: None,
                        safe_rewind_anchors: Vec::new(),
                        last_safe_rewind_anchor: None,
                        last_assistant_uuid: None,
                        pending_rewind: None,
                        start_gate: Arc::new(tokio::sync::Mutex::new(())),
                        pending_warnings: Vec::new(),
                        emitted_startup_warnings: false,
                        process: None,
                        process_channel: ClaudeChannel::default(),
                        adopted_bridge: None,
                        process_selfcheck: None,
                        mcp_config_file: None,
                    }),
                    tail_strip_guard: Mutex::new(TailStripGuard::default()),
                    cache_baseline: Mutex::new(None),
                })
            })
            .clone();
        if let Ok(mut g) = entry.state.try_lock() {
            let gate = g.start_gate.clone();
            let Ok(_idle) = gate.try_lock() else { return entry.clone(); };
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

    /// 显式在 `Idle` 边界执行一次转写尾部思考剥离 / Explicitly trigger Idle-boundary tail thinking strip.
    pub fn strip_tail(
        &self,
        session_id: &str,
        transcript_path: Option<&Path>,
        dry_run: bool,
    ) -> BoxFuture<Result<ClaudeTailStripResult, ProviderError>> {
        let session_id = session_id.to_owned();
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(&session_id).cloned()
        };
        let explicit_path = transcript_path.map(Path::to_path_buf);
        let config = self.config.clone();
        let caps = self.capabilities();
        Box::pin(async move {
            if !config.enable_thinking_tail_strip || !caps.can_tail_strip_thinking {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: "tail_strip_thinking (disabled or degraded)".to_owned(),
                });
            }
            let entry = entry.ok_or_else(|| ProviderError::Protocol {
                message: format!("claude session not found: {session_id}"),
            })?;
            let g = entry.state.lock().await;
            if !entry.apply_capabilities(caps).can_tail_strip_thinking {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: "tail_strip_thinking (degraded after cache miss)".to_owned(),
                });
            }
            let proc_client = g.process.clone().ok_or_else(|| ProviderError::Transport {
                message: format!("claude-bridge process not running for session {session_id}"),
                retryable: false,
            })?;
            let resolved_path = explicit_path.or_else(|| {
                g.claude_session_id.as_deref().and_then(|csid| {
                    resolve_claude_transcript_path(
                        csid,
                        Path::new(&g.workspace_root),
                        config.effective_claude_config_dir(),
                    )
                })
            });
            let Some(tpath) = resolved_path else {
                return Err(ProviderError::Protocol {
                    message: "transcript_path could not be resolved for tail strip".to_owned(),
                });
            };
            let res = proc_client
                .call_rpc(
                    "strip_tail",
                    json!({
                        "transcript_path": tpath.to_string_lossy(),
                        "dry_run": dry_run,
                    }),
                    config.rpc_timeout,
                )
                .await?;
            Ok(ClaudeTailStripResult {
                changed: res.get("changed").and_then(Value::as_bool).unwrap_or(false),
                stripped_blocks: res
                    .get("strippedBlocks")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                dropped_entries: res
                    .get("droppedEntries")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                backup_path: res
                    .get("backupPath")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                reason: res.get("reason").and_then(Value::as_str).map(str::to_owned),
            })
        })
    }

    /// 当前活跃回合的 run_id（无活跃回合时返回 None）/ Run id of the active turn, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| !c.finished.load(Ordering::Acquire))
            .map(|c| c.run_id.clone())
    }

    /// 服务退出时关闭全部桥接进程与临时 MCP 配置，等待完成（带超时），再强杀残留进程。
    /// Close every bridge process on service exit, bounded by `timeout`, then force-kill leftovers.
    pub async fn shutdown(&self, timeout: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        let (mut closing, entries) = {
            // Snapshot both sets under the same lock as close_session.
            let mut closing = self.closing.lock().expect("closing sessions");
            let sids: Vec<_> = self.sessions.lock().expect("sessions").keys().cloned().collect();
            for sid in &sids {
                self.signal_session_cancel(sid);
            }
            let mut map = self.sessions.lock().expect("sessions");
            let entries: Vec<_> = sids.iter().filter_map(|sid| map.remove(sid)).collect();
            (std::mem::take(&mut *closing), entries)
        };
        let count = entries.len();
        let rpc_timeout = self.config.shutdown_timeout;
        let graceful = async move {
            let mut clients = Vec::new();
            for entry in &entries {
                let mut g = entry.state.lock().await;
                if let Some(p) = g.process.take() {
                    clients.push(p);
                }
                g.cleanup_process_and_files();
            }
            for client in &clients {
                let _ = client
                    .call_rpc(
                        "shutdown",
                        json!({ "reason": "service_shutdown" }),
                        rpc_timeout,
                    )
                    .await;
            }
            clients
        };
        match tokio::time::timeout_at(deadline, graceful).await {
            Ok(clients) => {
                for client in &clients {
                    client.kill();
                }
            }
            // 超时：entries 在超时的 future 内被丢弃，Drop 会强杀进程并清理临时文件。
            Err(_) => {}
        }
        // A prior close_session may have removed a still-running child from sessions.
        if tokio::time::timeout_at(deadline, async {
            while closing.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            // A cancelled turn can still own its closed session entry. Force-reap
            // its child even if aborting the close task does not drop that entry.
            let clients: Vec<_> = self.active_turns.lock().expect("active_turns")
                .values().filter_map(|turn| turn.process.clone()).collect();
            for client in clients {
                client.kill();
            }
            closing.shutdown().await;
        }
        count
    }

    /// 关闭并清理会话进程与临时 MCP 配置 / Close session process and clean up temp files.
    pub fn close_session(&self, session_id: &str) {
        let mut closing = self.closing.lock().expect("closing sessions");
        while closing.try_join_next().is_some() {}
        self.signal_session_cancel(session_id);
        let removed = self.sessions.lock().expect("sessions").remove(session_id);
        if let Some(entry) = removed {
            let shutdown_timeout = self.config.shutdown_timeout;
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                // Dropping the sender (completion or abort) wakes a waiting respawn.
                let (closed_tx, closed_rx) = tokio::sync::watch::channel(());
                {
                    let mut pending = self.closing_by_session.lock().expect("closing by session");
                    pending.retain(|_, rxs| { rxs.retain(|rx| rx.has_changed().is_ok()); !rxs.is_empty() });
                    pending.entry(session_id.to_owned()).or_default().push(closed_rx);
                }
                closing.spawn_on(async move {
                    let _closed = closed_tx;
                    let mut g = entry.state.lock().await;
                    if let Some(proc_client) = g.process.as_ref() {
                        let _ = proc_client
                            .call_rpc("shutdown", json!({ "reason": "session_closed" }), shutdown_timeout)
                            .await;
                    }
                    g.cleanup_process_and_files();
                }, &rt);
            } else if let Ok(mut g) = entry.state.try_lock() {
                g.cleanup_process_and_files();
            }
        }
    }

    /// 启动单个 Claude 回合（自动管理进程初始化、自检退化告警、MCP 透传、闪回、Idle 尾部剥离）。
    #[allow(clippy::too_many_arguments)]
    pub fn run_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<ClaudeMcpSessionEnv>,
        thinking: ThinkingLevel,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let mut opts = ClaudeTurnOptions::with_thinking(thinking);
        opts.mcp_env = mcp_env;
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            opts,
            cancel,
        )
    }

    /// The last completed SDK prefix, without prompts or credentials.
    pub fn cache_baseline(&self, session_id: &str) -> Option<ClaudeCacheBaseline> {
        let entry = self.sessions.lock().expect("sessions").get(session_id).cloned()?;
        let baseline = entry.cache_baseline.lock().expect("cache baseline").clone();
        baseline
    }

    pub fn restored_cache_keepalive(&self, session: &str, cwd: PathBuf, baseline: ClaudeCacheBaseline, remaining: Duration, cancel: CancellationToken)
        -> BoxFuture<Result<(TokenUsage, Option<f64>, Option<u64>), ProviderError>>
    {
        let selected = Arc::clone(&self.channel);
        let cfg = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let env = self.build_spawn_env(baseline.channel);
        let entry = self.ensure_session_entry(session, "", "", &[]);
        let active = Arc::clone(&self.active_turns);
        let session = session.to_owned();
        let expiry = tokio::time::Instant::now() + remaining;
        Box::pin(async move {
            let mismatch = || ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() };
            let gate = entry.state.lock().await.start_gate.clone();
            let _gate = gate.lock().await;
            {
                let state = entry.state.lock().await;
                if active.lock().expect("active turns").get(&session).is_some_and(|turn| !turn.finished.load(Ordering::Acquire)) || state.pending_rewind.is_some() || state.claude_session_id.as_ref().is_some_and(|id| id != &baseline.native_id) {
                    return Err(mismatch());
                }
            }
            if baseline.channel == ClaudeChannel::InteractiveCli || *selected.lock().expect("Claude channel") != baseline.channel {
                return Err(mismatch());
            }
            let transcript = resolve_claude_transcript_path(&baseline.native_id, &cwd, cfg.effective_claude_config_dir())
                .filter(|p| p.is_file()).ok_or_else(mismatch)?;
            let script = cfg.bridge_script.as_deref().ok_or_else(mismatch)?;
            let client = BridgeProcessClient::start(runner.spawn(&resolve_node_bin(cfg.node_bin.as_deref()), script, &cwd, &env)?, Arc::default());
            let work = async {
                let mut init = json!({"cwd":harness_process::path_for_node(&cwd),"model":baseline.recipe.model,"session_id":baseline.native_id});
                if let Some(exe) = &cfg.cli_executable { init["cli_executable"] = json!(harness_process::path_for_node(exe)); }
                client.call_rpc("initialize", init, cfg.init_timeout).await?;
                let mcp_script = cfg.mcp_server_script.as_deref().map(harness_process::path_for_node);
                client.call_rpc("restore_cache_baseline", json!({"recipe":baseline.recipe,"transcript_path":harness_process::path_for_node(&transcript),"mcp_script":mcp_script}), cfg.rpc_timeout).await?;
                if tokio::time::Instant::now() >= expiry {
                    return Err(ProviderError::CapabilityUnsupported { capability: "cache_ttl_expired".into() });
                }
                let value = client.call_rpc("cache_keepalive", json!({"timeout_ms":60000}), Duration::from_secs(70)).await?;
                Ok((parse_claude_usage(&value["usage"], &QuotaBucketId::new("claude:weekly")), value["cost_usd"].as_f64(), value["max_output_tokens"].as_u64()))
            };
            let result = tokio::select! { biased; _ = cancel.cancelled() => Err(ProviderError::Cancelled), res = work => res };
            client.kill();
            result
        })
    }

    /// Ephemeral SDK fork. Shares the real-turn start gate; never changes native refs or emits model messages.
    pub fn cache_keepalive(&self, session_id: &str) -> BoxFuture<Result<(TokenUsage, Option<f64>, Option<u64>), ProviderError>> {
        let entry=self.sessions.lock().expect("sessions").get(session_id).cloned();
        let selected=Arc::clone(&self.channel);
        Box::pin(async move {
            let entry=entry.ok_or_else(||ProviderError::Protocol{message:"keepalive has no live SDK baseline".into()})?;
            let gate=entry.state.lock().await.start_gate.clone(); let _lock=gate.lock().await;
            let client = {
                let state = entry.state.lock().await;
                let channel = *selected.lock().expect("Claude channel");
                if channel == ClaudeChannel::InteractiveCli {
                    return Err(ProviderError::CapabilityUnsupported { capability: "Interactive Claude CLI has no verified ephemeral fork; keepalive unavailable".into() });
                }
                if state.process_channel != channel {
                    return Err(ProviderError::CapabilityUnsupported { capability: "keepalive requires a completed turn on the selected Claude channel".into() });
                }
                state.process.clone().ok_or_else(|| ProviderError::Protocol { message: "keepalive bridge closed".into() })?
            };
            let value=client.call_rpc("cache_keepalive",json!({"timeout_ms":60000}),Duration::from_secs(70)).await?;
            Ok((parse_claude_usage(&value["usage"],&QuotaBucketId::new("claude:weekly")),value["cost_usd"].as_f64(),value["max_output_tokens"].as_u64()))
        })
    }

    pub async fn hot_control(&self, session_id:&str, run_id:&str, op:&str, id:u64, line:Option<&str>)
        -> Result<Value, ProviderError> {
        // A cancelling turn cannot be armed, but its interrupt ACK may itself
        // be behind the keeper's stdout fence. Release that exact transport
        // even during cancellation; never target a replacement turn.
        let client = if op == "hot_release" {
            let turns = self.active_turns.lock().expect("active_turns");
            let Some(turn) = turns.get(session_id).filter(|t| t.run_id == run_id) else {
                return Ok(json!({"released":false}));
            };
            turn.process.clone().ok_or_else(|| ProviderError::Protocol {
                message: "Claude release has no transport".into(),
            })?
        } else {
            self.hot_turn(session_id, run_id)?.0
        };
        let mut params = json!({"deploy_id":id,"turn_id":run_id});
        if let Some(line)=line { params["line"]=json!(line); }
        client.call_rpc(op, params, self.config.rpc_timeout).await
    }

    /// Match the SDK's own top-level tool_use IDs, not JSON-RPC IDs or the adapter's UUID.
    pub async fn hot_park_wait(&self, sid: &str, run: &str, deploy: u64, tools: Vec<String>) -> Result<(),ProviderError> {
        let (client, _) = self.hot_turn(sid, run)?;
        client.call_rpc("hot_park_wait",json!({"deploy_id":deploy,"tool_use_ids":tools}),self.config.rpc_timeout).await?;
        Ok(())
    }
    /// Park a turn that is still inside one model stream. False means the bridge saw open tools,
    /// nested work or host calls, or is an older bridge without the op; the caller keeps waiting.
    pub async fn hot_park_stream(&self, sid: &str, run: &str, deploy: u64) -> Result<bool,ProviderError> {
        let (client, _) = self.hot_turn(sid, run)?;
        let reply = client.call_rpc("hot_park_stream",json!({"deploy_id":deploy}),self.config.rpc_timeout).await?;
        Ok(reply["parked"] == true)
    }
    fn hot_turn(&self, sid:&str, run:&str) -> Result<(Arc<BridgeProcessClient>, Arc<tokio::sync::watch::Sender<Option<u64>>>),ProviderError> {
        self.active_turns.lock().unwrap().get(sid)
            .filter(|t| t.run_id == run && !t.cancel_started.load(Ordering::Acquire))
            .and_then(|t| Some((t.process.clone()?,t.parked.clone())))
            .ok_or_else(|| ProviderError::Protocol{message:"Claude turn no longer active".into()})
    }

    pub fn hot_active_turns(&self)->Vec<(String,String)> {
        self.active_turns.lock().unwrap().iter().map(|(sid,t)|(sid.clone(),t.run_id.clone())).collect()
    }

    pub async fn hot_wait_parked(&self, sid:&str, run:&str, id:u64) -> Result<(),ProviderError> {
        let (_,state) = self.hot_turn(sid,run)?;
        let mut rx = state.subscribe();
        rx.wait_for(|v| *v == Some(id)).await.map(|_| ()).map_err(|_| ProviderError::Protocol{message:"Claude turn closed before batch boundary".into()})
    }

    /// Only after a durable, accepted fence; shutdown/drops may not terminate this SDK iterator.
    pub fn supports_hot_attach(&self) -> bool { self.runner.supports_hot_attach() }

    /// Open the retained keeper session before READY. No initialize, command or stream
    /// parser is started, and the keeper still holds all bytes after the fence.
    pub fn prepare_running_batch(&self, sid: &str) -> Result<PreparedClaudeBatch, ProviderError> {
        let transport = self.runner.attach_session(sid)?;
        Ok(PreparedClaudeBatch { transport, tool_cancel: CancellationToken::new() })
    }

    pub fn hot_preserve(&self, sid:&str, run:&str)->Result<(),ProviderError> {
        let (p,_) = self.hot_turn(sid,run)?;
        p.detached.store(true, Ordering::Release);
        Ok(())
    }

    pub fn run_turn_with_options(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: ClaudeTurnOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_or_attach_batch(session_id.into(), run_id.into(), model_id.into(), workspace_root.into(),
            system_layers, user_prompt.into(), options, cancel, None)
    }

    /// Reuses the running iterator and its parser. No initialize, rewind or send_turn RPC.
    pub fn attach_running_batch(&self, batch: ClaudeRunningBatch, prepared:PreparedClaudeBatch,
        mcp_env: ClaudeMcpSessionEnv, cancel: CancellationToken) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let mut options = ClaudeTurnOptions::with_thinking(batch.thinking);
        options.capture_cache_baseline = batch.capture_cache_baseline;
        options.enable_thinking_tail_strip = Some(batch.strip_for_turn);
        options.mcp_env = Some(mcp_env);
        self.run_or_attach_batch(batch.session_id.clone(), batch.run_id.clone(), batch.model_id.clone(),
            batch.workspace_root.clone(), batch.system_layers.clone(), String::new(), options, cancel, Some((batch,prepared)))
    }

    fn run_or_attach_batch(&self, session_id: String, run_id: String, model_id: String,
        workspace_root: String, system_layers: Vec<String>, user_prompt: String,
        options: ClaudeTurnOptions, cancel: CancellationToken, attach: Option<(ClaudeRunningBatch,PreparedClaudeBatch)>)
        -> BoxFuture<Result<BackendStream, ProviderError>> {
        let sessions = Arc::clone(&self.sessions);
        let strip_for_turn = options.enable_thinking_tail_strip.unwrap_or(true);

        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let active_turns = Arc::clone(&self.active_turns);
        let session_entry =
            self.ensure_session_entry(&session_id, &model_id, &workspace_root, &system_layers);
        let selected = Arc::clone(&self.channel);
        let channel = attach.as_ref().map(|(b,_)| b.channel).unwrap_or_else(||self.channel());
        let env_vars = self.build_spawn_env(channel);
        let rewind_config_dir = self.rewind_config_dir().map(Path::to_path_buf);
        let startup_selfcheck_arc = Arc::clone(&self.startup_selfcheck);
        let capabilities_arc = Arc::clone(&self.capabilities);
        let quota=Arc::clone(self.channel_quota(channel));
        let closing_by_session = Arc::clone(&self.closing_by_session);

        Box::pin(async move {
            let publish_check = |report: &ClaudeSelfCheckReport| {
                if *selected.lock().expect("Claude channel") == channel {
                    *capabilities_arc.lock().expect("capabilities") = report.capabilities.clone();
                    *startup_selfcheck_arc.lock().expect("startup_selfcheck") = Some(report.clone());
                }
            };
            let start_gate = session_entry.state.lock().await.start_gate.clone();
            let _start_guard = start_gate.lock().await;
            let turn_tool_cancel = attach.as_ref().map(|(_,p)|p.tool_cancel.clone()).unwrap_or_default();
            let turn_tool_guard = turn_tool_cancel.clone().drop_guard();

            let (client, channel_owner, mut frame_rx, initial_parser, mut starting_turn,
                 startup_warnings, ws_root_for_strip) = if let Some((batch, prepared)) = attach {
            if let Some(cb) = options.mcp_env.as_ref().and_then(|mcp|mcp.on_turn_tool_cancel.as_ref()) {
                cb(turn_tool_cancel.clone());
            }
                // Install the receiver before the pump reads even the first suffix byte.
                let spawned = prepared.transport;
                let (tx, rx) = mpsc::unbounded_channel();
                let owner = batch.next_rpc;
                let client = BridgeProcessClient::start_with_channel(spawned, quota.clone(), Some((owner, tx)), owner + 1);
                let mut guard = session_entry.state.lock().await;
                guard.thinking = batch.thinking;
                guard.process_channel = batch.channel;
                guard.process_selfcheck = Some(batch.selfcheck.clone());
                publish_check(&batch.selfcheck);
                guard.last_assistant_uuid = batch.last_assistant_uuid;
                guard.safe_rewind_anchors = batch.safe_rewind_anchors;
                guard.last_safe_rewind_anchor = batch.last_safe_rewind_anchor;
                guard.claude_session_id = batch.parser.claude_session_id.clone();
                guard.process = Some(client.clone());
                guard.adopted_bridge = Some(AdoptedBridge::default());
                guard.mcp_config_file = batch.mcp_file;
                guard.emitted_startup_warnings = true;
                *session_entry.tail_strip_guard.lock().unwrap() = batch.tail_guard;
                (client, owner, rx, batch.parser, None, Vec::new(), batch.workspace_root)
            } else {
            let prev_turn = {
                active_turns
                    .lock()
                    .expect("active_turns")
                    .get(&session_id)
                    .cloned()
            };
            if let Some(prev) = prev_turn {
                if !prev.finished.load(Ordering::Acquire) {
                    if !prev.cancel_started.swap(true, Ordering::AcqRel) {
                        let _ = prev.cancel_tx.send(());
                    }
                    if tokio::time::timeout(
                        config.shutdown_timeout + Duration::from_secs(2),
                        async {
                            while !prev.finished.load(Ordering::Acquire) {
                                prev.done.notified().await;
                            }
                        },
                    )
                    .await
                    .is_err()
                    {
                        // Do not switch channels while the old query can still emit events.
                        prev.tool_cancel.cancel();
                        if let Some(process) = &prev.process {
                            process.kill();
                        }
                        let _ = prev.cancel_tx.send(());
                        tokio::time::timeout(config.rpc_timeout + config.shutdown_timeout + Duration::from_secs(2), async {
                            while !prev.finished.load(Ordering::Acquire) { prev.done.notified().await; }
                        }).await.map_err(|_| ProviderError::Transport {
                            message: "old Claude turn did not finish cleanup after termination; refusing channel handoff".to_owned(),
                            retryable: true,
                        })?;
                    }
                }
            }

            let mut guard = session_entry.state.lock().await;
            *session_entry.cache_baseline.lock().expect("cache baseline") = None;
            guard.thinking = options.thinking;
            if !model_id.is_empty() {
                guard.model_id = model_id.clone();
            }
            if !workspace_root.is_empty() {
                guard.workspace_root = workspace_root.clone();
            }
            if !system_layers.is_empty() {
                guard.system_layers = system_layers.clone();
            }
            // 重启续接：仅在内存中尚无原生会话时套用持久化读回的 claude_session_id。
            if let Some(restore) = options.restore_session_id.as_deref() {
                let restore = restore.trim();
                if options.resume_session_at.is_some() && guard.claude_session_id.as_deref().is_some_and(|id| id != restore) {
                    return Err(ProviderError::Protocol { message: "UNSAFE_REWIND_ANCHOR: the native Claude session changed before rewind".to_owned() });
                }
                if !restore.is_empty() && guard.claude_session_id.is_none() {
                    guard.claude_session_id = Some(restore.to_owned());
                }
            }

            if channel == ClaudeChannel::InteractiveCli {
                                if !options.image_content.is_empty() || options.resume_session_at.is_some() || options.use_safe_anchor || guard.pending_rewind.is_some() {
                    return Err(ProviderError::CapabilityUnsupported { capability: "Interactive Claude CLI does not support images or rewind; select an SDK channel".into() });
                }
            }
            if let Some(native) = guard.claude_session_id.as_deref() {
                let interactive = channel == ClaudeChannel::InteractiveCli;
                let known_other_profile = guard.process_selfcheck.is_some()
                    && (guard.process_channel == ClaudeChannel::InteractiveCli) != interactive;
                let is_interactive_transcript = std::env::var_os("USERPROFILE").map(PathBuf::from)
                    .and_then(|home| resolve_claude_transcript_path(native, Path::new(&guard.workspace_root), Some(&home.join(".harness").join("claude-cli"))))
                    .is_some_and(|p| p.is_file());
                if known_other_profile || (!interactive && is_interactive_transcript) {
                    return Err(ProviderError::CapabilityUnsupported { capability: "旧会话属于另一 Claude 配置目录；请切回原通道或新建 Harness 会话 / Native conversation belongs to a different Claude profile".into() });
                }
            }
            let needs_spawn = guard.process_channel != channel || guard.process.as_ref().is_none_or(|p| p.is_closed());
            // The start gate serializes real turns and keepalive. Rewind still
            // needs the adopted bridge's anchor/diagnostic state for this turn.
            let mut refresh_adopted = false;
            if !needs_spawn && guard.pending_rewind.is_none() && options.resume_session_at.is_none() && !options.use_safe_anchor {
                if let (Some(adopted), Some(client), Some(native_id)) =
                    (&guard.adopted_bridge, &guard.process, &guard.claude_session_id)
                {
                    if client.pending_rpcs.lock().expect("pending RPCs").is_empty() {
                        if let Ok(status) = client.call_rpc("status", json!({}), config.rpc_timeout).await {
                            if status["session_id"].as_str() == Some(native_id) {
                                refresh_adopted = match status["hot_replace_ready"].as_bool() {
                                    Some(ready) => ready,
                                    None if adopted.legacy_ready(&status) => {
                                        // The deployed bridge closes its detached SDK/quota
                                        // drain within 1.5s of the result. The summary is
                                        // published after the drain was started.
                                        if let Some(at) = status["last_turn_summary"]["at_ms"].as_u64() {
                                            let elapsed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                                                .unwrap_or_default().as_millis().saturating_sub(u128::from(at));
                                            if elapsed < 1500 {
                                                tokio::time::sleep(Duration::from_millis((1500 - elapsed) as u64)).await;
                                            }
                                            true
                                        } else { false }
                                    }
                                    None => false,
                                };
                            }
                        }
                        refresh_adopted &= client.pending_rpcs.lock().expect("pending RPCs").is_empty();
                    }
                }
            }
            let needs_spawn = needs_spawn || refresh_adopted || guard.process.as_ref().is_some_and(|client| client.is_closed());
            if needs_spawn {
                let anchors = refresh_adopted.then(|| (std::mem::take(&mut guard.safe_rewind_anchors), guard.last_safe_rewind_anchor.take()));
                guard.cleanup_process_and_files();
                if let Some((observed, last)) = anchors {
                    guard.safe_rewind_anchors = observed;
                    guard.last_safe_rewind_anchor = last;
                }
            }

            let mcp_bundle = build_mcp_bundle(
                &session_id,
                &config,
                options.mcp_env.as_ref(),
                &mut guard.mcp_config_file,
            )?;

            if needs_spawn {
                let cwd_path = PathBuf::from(&guard.workspace_root);
                let script = config.bridge_script.as_deref().ok_or_else(|| {
                    let msg = "claude-bridge script (bridge/claude/main.mjs) not found".to_owned();
                    let degraded = ClaudeSelfCheckReport::degraded(msg.clone());
                    publish_check(&degraded);
                    ProviderError::Protocol { message: msg }
                })?;

                let sys_prompt = guard.system_layers.join("\n\n");
                let norm_model = normalize_claude_model(&guard.model_id);
                let mut init_params = json!({
                    "cwd": harness_process::path_for_node(&cwd_path).to_string_lossy(),
                    "model": norm_model,
                    "enable_thinking_tail_strip": config.enable_thinking_tail_strip,
                });
                if !sys_prompt.trim().is_empty() {
                    init_params["system_prompt"] = json!(sys_prompt);
                }
                if let Some(ref cli_exe) = config.cli_executable {
                    init_params["cli_executable"] = json!(harness_process::path_for_node(cli_exe).to_string_lossy());
                }
                if let Some(ref csid) = guard.claude_session_id {
                    init_params["session_id"] = json!(csid);
                }
                if let Some(ref mb) = mcp_bundle {
                    init_params["mcp_servers"] = mb.mcp_servers.clone();
                    init_params["mcp_config_path"] = json!(mb.mcp_config_path.to_string_lossy());
                }

                drop(guard);
                // A handoff/model switch closes the old conversation in the background;
                // its keeper bridge must be stopped before the same id is spawned again.
                let pending = closing_by_session.lock().expect("closing by session").remove(&session_id).unwrap_or_default();
                for mut closed in pending {
                    let _ = tokio::time::timeout(config.shutdown_timeout + Duration::from_secs(10), closed.changed()).await;
                }
                let node_bin = resolve_node_bin(config.node_bin.as_deref());
                let spawned = match runner.spawn_session(&session_id, &node_bin, script, &cwd_path, &env_vars) {
                    Ok(s) => s,
                    Err(e) => {
                        let degraded = ClaudeSelfCheckReport::degraded(e.to_string());
                        publish_check(&degraded);
                        return Err(e);
                    }
                };
                let client = BridgeProcessClient::start(spawned,quota.clone());
                let init_res = match client
                    .call_rpc("initialize", init_params, config.init_timeout)
                    .await
                {
                    Ok(res) => res,
                    Err(e) => {
                        client.kill();
                        let degraded = ClaudeSelfCheckReport::degraded(format!(
                            "claude-bridge initialize failed: {e}"
                        ));
                        publish_check(&degraded);
                        return Err(e);
                    }
                };

                let report =
                    parse_selfcheck_from_init_result(&init_res, config.enable_thinking_tail_strip);
                publish_check(&report);
                guard = session_entry.state.lock().await;
                if cancel.is_cancelled() || !sessions.lock().expect("sessions").get(&session_id).is_some_and(|current| Arc::ptr_eq(current, &session_entry)) {
                    client.kill();
                    return Err(ProviderError::Cancelled);
                }
                guard.pending_warnings = report.warnings.clone();
                guard.emitted_startup_warnings = false;

                if !report.available {
                    let msg = report
                        .error
                        .clone()
                        .unwrap_or_else(|| "Claude bridge transport unavailable".to_owned());
                    client.kill();
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!("claude_bridge: {msg}"),
                    });
                }

                guard.process = Some(client);
                guard.process_channel = channel;
                guard.process_selfcheck = Some(report);
            }

            let client = guard
                .process
                .clone()
                .ok_or_else(|| ProviderError::Transport {
                    message: "claude-bridge process unavailable".to_owned(),
                    retryable: false,
                })?;

            // Explicit options are a complete reservation and take precedence over the legacy command slot.
            let queued_rewind = guard.pending_rewind.take().filter(|_| options.resume_session_at.is_none());
            if queued_rewind.as_ref().is_some_and(|pending|
                guard.claude_session_id.as_deref() != Some(pending.native_session_id.as_str())
            ) {
                return Err(ProviderError::Protocol { message: "UNSAFE_REWIND_ANCHOR: the native Claude session changed after reservation".to_owned() });
            }
            let effective_resume_at = options
                .resume_session_at
                .clone()
                .or_else(|| queued_rewind.as_ref().map(|r| r.resume_session_at.clone()));
            let effective_squash = options
                .system_squash
                .clone()
                .or_else(|| queued_rewind.and_then(|r| r.system_squash));

            let active_caps = &guard.process_selfcheck.as_ref().expect("live Claude selfcheck").capabilities;
            if (effective_resume_at.is_some() || options.use_safe_anchor)
                && !active_caps.rewind_available
            {
                let reason = guard.process_selfcheck
                    .as_ref()
                    .and_then(|r| r.error.clone())
                    .unwrap_or_else(|| {
                        "rewind_available=false (degraded to window-handoff only)".to_owned()
                    });
                return Err(ProviderError::CapabilityUnsupported {
                    capability: format!("rewind_to: {reason}"),
                });
            }

            let effective_prompt = match effective_squash.filter(|s| !s.trim().is_empty()) {
                Some(sq) => format!("[Rewind-Squash Summary]\n{sq}\n\n{user_prompt}"),
                None => user_prompt.clone(),
            };

            let norm_model = normalize_claude_model(&guard.model_id);
            let (effort_opt, max_think_opt) = options.effort_levels.as_deref()
                .and_then(|levels| crate::capabilities::advertised_upper_effort(levels, guard.thinking))
                .map(bridge_effort_params)
                .unwrap_or_else(|| thinking_level_to_bridge_params(&norm_model, guard.thinking));
            let mut turn_params = json!({
                "prompt": effective_prompt,
                "model": norm_model,
                "streaming_input": options.streaming_input,
                "poll_quota": options.poll_quota,
            });
            if runner.supports_hot_attach() { turn_params["turn_id"] = json!(run_id); }
            if options.poll_quota {
                turn_params["quota_run_id"] = json!(run_id);
            }
            let tail_strip_guard = *session_entry.tail_strip_guard.lock().expect("tail_strip_guard");
            if tail_strip_guard.strikes > 0 {
                turn_params["tail_strip_guard"] = json!(tail_strip_guard);
            }
            if !options.image_content.is_empty() {
                let mut content=vec![json!({"type":"text","text":effective_prompt})];
                content.extend(options.image_content.clone());
                turn_params["prompt"]=json!(content);
                turn_params["streaming_input"]=json!(true);
            }
            if let Some(ttl)=options.cache_ttl_secs {turn_params["env"]=json!({"CLAUDE_CODE_PROMPT_CACHE_TTL":if ttl==3600{"1h"}else{"5m"}});}
            if let Some(handoff)=options.context_handoff.as_ref().filter(|_| channel != ClaudeChannel::InteractiveCli) { turn_params["context_handoff"]=handoff.0.clone(); }
            if let Some(endpoint) = &options.input_boundary_endpoint { turn_params["input_boundary_endpoint"] = json!(endpoint); }
            if let Some(endpoint) = &options.team_updates_endpoint { turn_params["team_updates_endpoint"] = json!(endpoint); }
            if options.team_resume { turn_params["team_resume"] = json!(true); }
            if options.team_root { turn_params["team_root"] = json!(true); }
            if let Some(eff) = effort_opt {
                turn_params["effort"] = json!(eff);
            }
            if let Some(mt) = max_think_opt {
                turn_params["max_thinking_tokens"] = json!(mt);
            }
            if let Some(ref csid) = guard.claude_session_id {
                turn_params["session_id"] = json!(csid);
            }
            if let Some(ref anchor) = effective_resume_at {
                turn_params["resume_session_at"] = json!(anchor);
            } else if options.use_safe_anchor {
                turn_params["use_safe_anchor"] = json!(true);
            }
            if effective_resume_at.is_some() || options.use_safe_anchor {
                if let Some(path) = guard.claude_session_id.as_deref().and_then(|id|
                    resolve_claude_transcript_path(id, Path::new(&guard.workspace_root), rewind_config_dir.as_deref())
                ) {
                    turn_params["transcript_path"] = json!(path);
                }
            }
            let sys_prompt = guard.system_layers.join("\n\n");
            if !sys_prompt.trim().is_empty() {
                turn_params["system_prompt"] = json!(sys_prompt);
            }
            if let Some(ref mb) = mcp_bundle {
                turn_params["mcp_servers"] = mb.mcp_servers.clone();
                turn_params["mcp_config_path"] = json!(mb.mcp_config_path.to_string_lossy());
            }

            let op_name = if effective_resume_at.is_some() || options.use_safe_anchor {
                "rewind"
            } else {
                "send_turn"
            };

            if let Some(cb) = options.mcp_env.as_ref().and_then(|mcp|mcp.on_turn_tool_cancel.as_ref()) {
                cb(turn_tool_cancel.clone());
            }
            let (channel_owner, frame_rx) = client.install_turn_channel()?;
            let starting_turn = StartingClaudeTurn {
                client: Arc::clone(&client),
                channel_owner,
                tool_cancel: turn_tool_cancel.clone(),
                armed: true,
            };
            drop(guard);
            let ack = client.call_rpc(op_name, turn_params, config.rpc_timeout).await;
            guard = session_entry.state.lock().await;
            if let Err(e) = ack {
                client.clear_turn_channel(channel_owner);
                guard.cleanup_process_and_files();
                return Err(e);
            }

            let startup_warnings = if !guard.emitted_startup_warnings {
                guard.emitted_startup_warnings = true;
                guard.pending_warnings.clone()
            } else {
                Vec::new()
            };
            let ws_root_for_strip = guard.workspace_root.clone();
            drop(guard);
            (client, channel_owner, frame_rx, ClaudeStreamParser::new().with_defer_finished(true),
             Some(starting_turn), startup_warnings, ws_root_for_strip)
            };

            let (ev_tx, ev_rx) = mpsc::unbounded_channel();
            for w in startup_warnings {
                let _ = ev_tx.send(Ok(BackendEvent::Warning {
                    message: format!("[{}] {}", w.code, w.message),
                }));
            }

            let parked = Arc::new(tokio::sync::watch::channel(None).0);
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            let cancel_started_flag = Arc::new(AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let finished_flag = Arc::new(AtomicBool::new(false));
            {
                active_turns.lock().expect("active_turns").insert(
                    session_id.clone(),
                    ActiveClaudeTurnControl {
                        parked: parked.clone(),
                        run_id: run_id.clone(),
                        cancel_tx,
                        cancel_started: Arc::clone(&cancel_started_flag),
                        done: Arc::clone(&done_notify),
                        finished: Arc::clone(&finished_flag),
                        process: Some(Arc::clone(&client)),
                        tool_cancel: turn_tool_cancel.clone(),
                    },
                );
            }

            let session_entry_bg = Arc::clone(&session_entry);
            let capabilities_bg = Arc::clone(&capabilities_arc);
            let active_turns_bg = Arc::clone(&active_turns);
            let session_id_bg = session_id.clone();
            let activity = options.mcp_env.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();

            tokio::spawn(async move {
                let _turn_tool_guard = turn_tool_guard;
                let mut reached_idle = false;
                let mut terminal_fault = false;
                let mut parser = initial_parser;
                let mut was_cancelled = false;
                let mut cancel_count = 0usize;
                let mut terminal_announced = false;
                let mut cache_baseline_available = false;
                let mut turn_deadline = tokio::time::Instant::now() + config.turn_timeout;

                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = cancel.cancelled(), if !was_cancelled => {
                            was_cancelled = true;
                            cancel_started_flag.store(true, Ordering::Release);
                            cancel_count += 1;
                            turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.shutdown_timeout + Duration::from_secs(2));
                            let _ = client.call_rpc("interrupt", json!({ "reason": "cancellation_token" }), config.rpc_timeout).await;
                            continue;
                        }
                        Some(_) = cancel_rx.recv() => {
                            was_cancelled = true;
                            cancel_started_flag.store(true, Ordering::Release);
                            cancel_count += 1;
                            if cancel_count >= 2 {
                                turn_tool_cancel.cancel();
                                client.kill();
                                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                break;
                            } else {
                                turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.shutdown_timeout + Duration::from_secs(2));
                                let _ = client.call_rpc("interrupt", json!({ "reason": "signal_cancel" }), config.rpc_timeout).await;
                                continue;
                            }
                        }
                        _ = async {
                            if was_cancelled || terminal_fault {
                                tokio::time::sleep_until(turn_deadline).await;
                            } else {
                                activity.idle_until(turn_deadline, config.turn_timeout).await;
                            }
                        } => {
                            turn_tool_cancel.cancel();
                            client.kill();
                            let error = if was_cancelled {
                                ProviderError::Cancelled
                            } else {
                                ProviderError::Transport {
                                    message: if terminal_fault {
                                        "claude-bridge entered terminal fault state without a fatal error diagnostic".to_owned()
                                    } else {
                                        format!("claude-bridge turn timed out after {:?}", config.turn_timeout)
                                    },
                                    retryable: true,
                                }
                            };
                            let _ = ev_tx.send(Err(error));
                            break;
                        }
                        maybe_frame = frame_rx.recv() => match maybe_frame {
                            Some(f) => {
                                // 超时按空闲计：桥还在出帧（模型在跑多步工具）就顺延，避免长任务在第 10 分钟被硬杀。
                                // Idle-based turn timeout: any bridge frame extends the deadline unless cancelling or faulted.
                                if !was_cancelled && !terminal_fault {
                                    turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                                }
                                f
                            }
                            None => BridgeOutputFrame::StdoutClosed(None),
                        }
                    };

                    match frame {
                        BridgeOutputFrame::StdoutClosed(detail) => {
                            if was_cancelled {
                                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                            } else {
                                for ev in parser.finish_on_eof(detail.as_deref()) {
                                    let _ = ev_tx.send(ev);
                                }
                            }
                            break;
                        }
                        BridgeOutputFrame::Event(val) => {
                            let ev_name = val.get("event").and_then(Value::as_str).unwrap_or("");
                            if ev_name == "hot_parked" {
                                parked.send_replace(val["data"]["deploy_id"].as_u64());
                                continue;
                            }
                            if ev_name == "hot_fence" {
                                let Some(deploy_id) = val["data"]["deploy_id"].as_u64() else { continue };
                                // No half terminal, pending RPC, or rewind may cross the cut.
                                let guard = session_entry_bg.state.lock().await;
                                if *parked.borrow() == Some(deploy_id) && !was_cancelled && !terminal_fault &&
                                   !parser.has_finished() && !terminal_announced && parser.pending_finished.is_none() &&
                                   parser.claude_session_id.is_some() && guard.pending_rewind.is_none() &&
                                   client.pending_rpcs.lock().unwrap().is_empty() {
                                    let batch = ClaudeRunningBatch {
                                        session_id:session_id_bg.clone(), run_id:run_id.clone(), channel,
                                        model_id:guard.model_id.clone(), workspace_root:guard.workspace_root.clone(),
                                        thinking:guard.thinking, system_layers:guard.system_layers.clone(),
                                        safe_rewind_anchors:guard.safe_rewind_anchors.clone(),
                                        last_safe_rewind_anchor:guard.last_safe_rewind_anchor.clone(),
                                        last_assistant_uuid:guard.last_assistant_uuid.clone(),
                                        selfcheck:guard.process_selfcheck.clone().expect("initialized active bridge"),
                                        mcp_file:guard.mcp_config_file.clone(), parser:parser.clone(),
                                        tail_guard:*session_entry_bg.tail_strip_guard.lock().unwrap(),
                                        next_rpc:client.req_seq.load(Ordering::Relaxed),
                                        capture_cache_baseline:options.capture_cache_baseline, strip_for_turn,
                                    };
                                    let _ = ev_tx.send(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                                        item:NativeItem { backend:"claude-bridge".into(), kind:"keeper_fence".into(),
                                            payload:json!({"deploy_id":deploy_id,"provider":batch}) }
                                    })));
                                }
                                continue;
                            }
                            let is_idle_transition = ev_name == "state_changed"
                                && val
                                    .get("data")
                                    .and_then(|d| d.get("to"))
                                    .and_then(Value::as_str)
                                    == Some("Idle");
                            let is_terminal_fault_transition = ev_name == "state_changed"
                                && matches!(
                                    val.get("data")
                                        .and_then(|d| d.get("to"))
                                        .and_then(Value::as_str),
                                    Some("Failed" | "Uncertain" | "Closed")
                                );

                            if ev_name == "turn_completed" {
                                terminal_announced = true;
                                cache_baseline_available = val["data"]["cache_baseline_available"].as_bool() == Some(true);
                            }
                            let parsed = parser.feed_value(&val);
                            if let Some(guard) = parser.tail_strip_guard {
                                *session_entry_bg.tail_strip_guard.lock().expect("tail_strip_guard") = guard;
                            }
                            {
                                let mut g = session_entry_bg.state.lock().await;
                                if let Some(adopted) = g.adopted_bridge.as_mut() {
                                    adopted.observe(&val);
                                }
                                if ev_name == "window_handoff" {
                                    g.last_assistant_uuid = None;
                                    g.last_safe_rewind_anchor = None;
                                    g.safe_rewind_anchors.clear();
                                }
                                if let Some(csid) = parser.claude_session_id() {
                                    g.claude_session_id = Some(csid.to_owned());
                                }
                                if let Some(luuid) = parser.last_assistant_uuid() {
                                    g.last_assistant_uuid = Some(luuid.to_owned());
                                }
                                if let Some(anchor) = parser.safe_rewind_anchor() {
                                    g.last_safe_rewind_anchor = Some(anchor.to_owned());
                                }
                                for anchor in parser.observed_safe_anchors() {
                                    if !g.safe_rewind_anchors.contains(anchor) {
                                        g.safe_rewind_anchors.push(anchor.clone());
                                    }
                                }
                            }

                            let mut saw_fatal_err = false;
                            for item in parsed {
                                if item.is_err() {
                                    saw_fatal_err = true;
                                }
                                let _ = ev_tx.send(item);
                            }

                            if saw_fatal_err {
                                if was_cancelled {
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                }
                                break;
                            }

                            if is_idle_transition && !terminal_fault {
                                reached_idle = true;
                                let live_caps = capabilities_bg.lock().expect("capabilities").clone();
                                // Do not create another process-local strip/cache
                                // comparison on a bridge waiting to be retired.
                                let (adopted, anchors) = {
                                    let state = session_entry_bg.state.lock().await;
                                    (state.adopted_bridge.is_some(),
                                        runner.supports_hot_attach().then(|| state.safe_rewind_anchors.clone()))
                                };
                                let can_strip = !adopted && channel != ClaudeChannel::InteractiveCli && config.enable_thinking_tail_strip
                                    && strip_for_turn
                                    && config.auto_strip_tail_on_idle
                                    && !matches!(&parser.pending_finished, Some(ModelEvent::Finished { native_finish_reason: Some(reason), .. }) if reason == "harness_batch_boundary_end")
                                    && session_entry_bg.apply_capabilities(live_caps).can_tail_strip_thinking;
                                if can_strip && !was_cancelled {
                                    if let Some(csid) = parser.claude_session_id() {
                                        if let Some(tpath) = resolve_claude_transcript_path(
                                            csid,
                                            Path::new(&ws_root_for_strip),
                                            rewind_config_dir.as_deref(),
                                        ) {
                                            if tpath.is_file() {
                                                let mut strip_params = json!({
                                                    "transcript_path": tpath.to_string_lossy(),
                                                    "dry_run": false,
                                                    "drain_timeout_ms": 2500,
                                                });
                                                if let Some(anchors) = &anchors {
                                                    strip_params["protected_uuids"] = json!(anchors);
                                                }
                                                match client
                                                    .call_rpc("strip_tail", strip_params, config.rpc_timeout)
                                                    .await
                                                {
                                                    Ok(res) => {
                                                        if res.get("changed").and_then(Value::as_bool) == Some(false)
                                                            && res.get("reason").and_then(Value::as_str) == Some("quota_query_draining")
                                                        {
                                                            let _ = ev_tx.send(Ok(BackendEvent::Warning {
                                                                message: "[TAIL_STRIP_SKIPPED] quota_query_draining".to_owned(),
                                                            }));
                                                        }
                                                    }
                                                    Err(err) => {
                                                        let _ = ev_tx.send(Ok(BackendEvent::Warning {
                                                            message: format!("[TAIL_STRIP_SKIPPED] {err}"),
                                                        }));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                // Node queues strip diagnostics before its RPC response. Deliver them before Finished.
                                while let Ok(frame) = frame_rx.try_recv() {
                                    if let BridgeOutputFrame::Event(value) = frame {
                                        for item in parser.feed_value(&value) {
                                            let _ = ev_tx.send(item);
                                        }
                                    }
                                }
                                if !was_cancelled && cache_baseline_available && options.capture_cache_baseline {
                                    if let Some(id) = parser.claude_session_id() {
                                        if let Some(path) = resolve_claude_transcript_path(id, Path::new(&ws_root_for_strip), rewind_config_dir.as_deref()) {
                                            match client.call_rpc("cache_baseline", json!({"transcript_path":path}), config.rpc_timeout).await {
                                                Ok(value) => if let Ok(recipe) = serde_json::from_value(value) {
                                                    *session_entry_bg.cache_baseline.lock().expect("cache baseline") = Some(ClaudeCacheBaseline { native_id:id.to_owned(), channel, recipe });
                                                },
                                                // 失败时保活不会跨重启，必须留下线索。/ Without this the baseline is silently never persisted.
                                                Err(error) => eprintln!("claude cache baseline {id}: {error}"),
                                            }
                                        }
                                    }
                                }
                                if was_cancelled {
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                } else if let Some(fin_item) = parser.flush_on_idle() {
                                    reached_idle = fin_item.is_ok();
                                    let _ = ev_tx.send(fin_item);
                                } else if !parser.has_finished() {
                                    reached_idle = false;
                                    // Idle without result/turn_completed must fail explicitly, never end as a silent empty turn.
                                    let _ = ev_tx.send(Err(ProviderError::Transport {
                                        message: "claude-bridge reached Idle without a result/turn_completed (refusing silent truncation)".to_owned(),
                                        retryable: true,
                                    }));
                                }
                                break;
                            }

                            if is_terminal_fault_transition {
                                // Fatal error follows state_changed. Consume it, but invalidate immediately.
                                terminal_fault = true;
                                client.closed.store(true, Ordering::Release);
                                turn_deadline = turn_deadline
                                    .min(tokio::time::Instant::now() + config.rpc_timeout);
                            }
                        }
                    }
                }

                turn_tool_cancel.cancel();
                if !reached_idle || client.is_closed() {
                    client.kill();
                    let mut g = session_entry_bg.state.lock().await;
                    if g.process.as_ref().is_some_and(|p| Arc::ptr_eq(p, &client)) {
                        g.cleanup_process_and_files();
                    }
                }
                client.clear_turn_channel(channel_owner);
                {
                    let mut turns = active_turns_bg.lock().expect("active_turns");
                    if turns
                        .get(&session_id_bg)
                        .is_some_and(|c| c.run_id == run_id)
                    {
                        turns.remove(&session_id_bg);
                    }
                }
                finished_flag.store(true, Ordering::Release);
                done_notify.notify_one();
            });

            // No await between spawn and disarm: ownership transfers atomically with
            // respect to cancellation of this future by an outer tokio::select!.
            if let Some(ref mut start) = starting_turn { start.armed = false; }
            Ok(Box::pin(ChannelBackendStream { rx: ev_rx }) as BackendStream)
        })
    }
}

impl SessionBackendFactory for ClaudeBridge {
    fn open(&self, spec: OpenSession) -> BoxFuture<Result<OpenedBackend, ProviderError>> {
        let sid = spec.session_id.as_str().to_owned();
        let entry = self.ensure_session_entry(
            &sid,
            &spec.model_id,
            &spec.workspace_root,
            &spec.system_layers,
        );
        let selfcheck_fut = self.startup_self_check();
        let resume_ref = spec.resume_checkpoint_ref.clone();
        let thinking = spec.thinking;
        Box::pin(async move {
            let report = selfcheck_fut.await;
            {
                let mut g = entry.state.lock().await;
                g.thinking = thinking;
                if let Some(ref cp) = resume_ref {
                    g.claude_session_id = Some(cp.clone());
                }
                g.pending_warnings = report.warnings.clone();
            }
            if !report.available {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: format!(
                        "claude_bridge: {}",
                        report.error.as_deref().unwrap_or("unavailable")
                    ),
                });
            }
            Ok(OpenedBackend {
                session_id: spec.session_id,
                provider_id: spec.provider_id,
                capabilities: entry.apply_capabilities(report.capabilities),
                backend_session_ref: resume_ref,
            })
        })
    }
}

impl BackendControl for ClaudeBridge {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>> {
        match cmd {
            BackendCommand::CancelStep { run_id, .. } => {
                let matched = {
                    let turns = self.active_turns.lock().expect("active_turns");
                    turns
                        .iter()
                        .find(|(_, c)| c.run_id == run_id.as_str())
                        .map(|(sid, c)| (sid.clone(), c.cancel_tx.clone()))
                };
                if let Some((sid, tx)) = matched {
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
                        .map(|(sid, _)| sid.clone())
                };
                if let Some(sid) = matched_sid {
                    let steer_fut = self.signal_session_steer(&sid, text);
                    Box::pin(async move {
                        let ok = steer_fut.await?;
                        Ok(BackendAck {
                            accepted: ok,
                            ack_ref: Some(sid),
                            detail: Some(if ok { "steered" } else { "steer ignored" }.to_owned()),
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
            BackendCommand::RewindTo {
                checkpoint_id: _,
                backend_checkpoint_ref,
                system_squash,
            } => {
                let caps = self.capabilities();
                if !caps.rewind_available {
                    let reason = self
                        .cached_self_check()
                        .and_then(|r| r.error)
                        .unwrap_or_else(|| {
                            "rewind_available=false (degraded to window-handoff only)".to_owned()
                        });
                    return Box::pin(async move {
                        Err(ProviderError::CapabilityUnsupported {
                            capability: format!("rewind_to: {reason}"),
                        })
                    });
                }

                // BackendControl has no caller session or checkpoint->session mapping. Never guess.
                let Some(anchor) = backend_checkpoint_ref.as_deref() else {
                    return Box::pin(async move {
                        Err(ProviderError::Protocol {
                        message: "AMBIGUOUS_REWIND_TARGET: checkpoint_id cannot identify a Claude session; provide backend_checkpoint_ref or call prepare_rewind(session_id, ...)".to_owned(),
                    })
                    });
                };
                let candidates: Option<Vec<String>> = self
                    .sessions
                    .lock()
                    .expect("sessions")
                    .iter()
                    .map(|(sid, entry)| {
                        entry.state.try_lock().ok().map(|g| {
                            g.safe_rewind_anchors.iter().any(|a| a == anchor).then(|| sid.clone())
                        })
                    })
                    .collect::<Option<Vec<_>>>()
                    .map(|items| items.into_iter().flatten().collect());
                let sid = match candidates.as_deref() {
                    Some([sid]) => sid.clone(),
                    _ => {
                        return Box::pin(async move {
                            Err(ProviderError::Protocol {
                        message: "AMBIGUOUS_REWIND_TARGET: cannot uniquely identify an idle Claude session for anchor".to_owned(),
                    })
                        })
                    }
                };
                let res = self.prepare_rewind(&sid, Some(anchor), &system_squash);
                Box::pin(async move {
                    let uuid = res?;
                    Ok(BackendAck {
                        accepted: true,
                        ack_ref: Some(uuid),
                        detail: Some(format!("scheduled resumeSessionAt for session {sid}")),
                    })
                })
            }
            BackendCommand::UpdateThinking { thinking } => {
                let entries: Vec<_> = self
                    .sessions
                    .lock()
                    .expect("sessions")
                    .values()
                    .cloned()
                    .collect();
                for entry in entries {
                    if let Ok(mut g) = entry.state.try_lock() {
                        g.thinking = thinking;
                    }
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

fn redact_claude_stderr_line<'a>(
    line: &'a str,
    api_key: Option<&str>,
    oauth_token: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    let mut out = std::borrow::Cow::Borrowed(line);
    for secret in [api_key, oauth_token].into_iter().flatten() {
        if !secret.is_empty() && out.contains(secret) {
            out = std::borrow::Cow::Owned(out.replace(secret, "[REDACTED]"));
        }
    }
    out
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn stderr_redaction_strips_both_api_key_and_oauth_token() {
        let line = "err key=sk-ant-secret-123 oauth=sk-ant-oat01-token-999 done";
        let safe = redact_claude_stderr_line(
            line,
            Some("sk-ant-secret-123"),
            Some("sk-ant-oat01-token-999"),
        );
        assert_eq!(safe, "err key=[REDACTED] oauth=[REDACTED] done");
        assert!(!safe.contains("sk-ant-secret-123"));
        assert!(!safe.contains("sk-ant-oat01-token-999"));
    }

    #[test]
    fn effective_claude_config_dir_honors_extra_env() {
        let mut cfg = ClaudeBridgeConfig::default();
        cfg.extra_env.push(("CLAUDE_CONFIG_DIR".to_owned(), "/tmp/custom-claude".to_owned()));
        assert_eq!(
            cfg.effective_claude_config_dir(),
            Some(Path::new("/tmp/custom-claude"))
        );
        cfg.claude_config_dir = Some(PathBuf::from("/tmp/explicit-claude"));
        assert_eq!(
            cfg.effective_claude_config_dir(),
            Some(Path::new("/tmp/explicit-claude"))
        );
    }

    #[test]
    fn thinking_block_dedup_prevents_duplicate_reasoning_across_stream_and_snapshots() {
        let mut parser = ClaudeStreamParser::new();
        let events1 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": { "type": "message_start", "message": { "id": "msg-think-1", "usage": {} } }
        }));
        assert!(events1.iter().all(|e| !matches!(e, Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { .. })))));
        let events2 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": "Step 1" } }
        }));
        assert_eq!(events2.len(), 1);
        // Snapshot with compacted index (1 instead of 0) and extended text should emit ONLY the suffix.
        let events3 = parser.feed_value(&json!({
            "type": "assistant",
            "message": {
                "id": "msg-think-1",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "thinking", "thinking": "Step 1. Step 2" }
                ]
            }
        }));
        let reasoning3: Vec<String> = events3
            .into_iter()
            .filter_map(|e| match e {
                Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning3, vec![". Step 2".to_owned()]);
        // Duplicate assistant snapshot emits ZERO additional ReasoningDelta.
        let events4 = parser.feed_value(&json!({
            "type": "assistant",
            "message": {
                "id": "msg-think-1",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "thinking", "thinking": "Step 1. Step 2", "signature": "sig1" }
                ]
            }
        }));
        let reasoning4: Vec<String> = events4
            .into_iter()
            .filter_map(|e| match e {
                Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text),
                _ => None,
            })
            .collect();
        assert!(reasoning4.is_empty());
    }

    #[test]
    fn stale_turn_cannot_replace_or_clear_another_owners_channel() {
        let client = BridgeProcessClient {
            stdin: Mutex::new(Box::new(std::io::sink())),
            pending_rpcs: Arc::new(Mutex::new(HashMap::new())),
            active_turn_tx: Arc::new(Mutex::new(None)),
            kill_fn: Arc::new(|| {}),
            closed: Arc::new(AtomicBool::new(false)),
            req_seq: AtomicU64::new(1),
            detached: AtomicBool::new(false),
            terminated: Mutex::new(false),
        };
        let (old, _rx) = client.install_turn_channel().unwrap();
        assert!(client.install_turn_channel().is_err());
        client.clear_turn_channel(old);
        let (new, mut rx) = client.install_turn_channel().unwrap();
        client.clear_turn_channel(old);
        assert!(client.install_turn_channel().is_err());
        client
            .active_turn_tx
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .1
            .send(BridgeOutputFrame::Event(json!({"event":"still_owned"})))
            .unwrap();
        assert!(matches!(rx.try_recv(), Ok(BridgeOutputFrame::Event(_))));
        client.clear_turn_channel(new);
        assert!(client.install_turn_channel().is_ok());
    }
}
