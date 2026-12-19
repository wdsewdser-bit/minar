use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{
    QuotaBucketId, RequestCapabilities, SquashStrategy, ThinkingLevel, ThinkingTextAvailability,
    TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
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

pub(super) fn user_home_dir() -> Option<PathBuf> {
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

pub(super) fn bridge_effort_params(thinking: ThinkingLevel) -> (Option<&'static str>, Option<u64>) {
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

pub(super) fn is_rate_limit_text(text: &str) -> bool {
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

pub(super) fn is_auth_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("unauthorized")
        || lower.contains("not logged in")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
        || lower.contains("login required")
        || lower.contains("pty_login_required")
}

pub(super) fn sanitize_path_token(raw: &str) -> String {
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

pub(super) fn parse_claude_usage(usage: &Value, quota_bucket_id: &QuotaBucketId) -> TokenUsage {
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
pub(super) struct TailStripGuard {
    pub(super) strikes: u8,
    pub(super) cooldown_turns_remaining: u8,
}

impl TailStripGuard {
    pub(super) const RESTORED: Self = Self { strikes: 1, cooldown_turns_remaining: 0 };
    pub(super) const PERMANENT: Self = Self { strikes: 2, cooldown_turns_remaining: 0 };

    pub(super) fn from_value(value: Option<&Value>) -> Option<Self> {
        let guard: Self = serde_json::from_value(value?.clone()).ok()?;
        matches!((guard.strikes, guard.cooldown_turns_remaining), (1, 0..=3) | (2, 0))
            .then_some(guard)
    }

    pub(super) fn is_degraded(self) -> bool {
        self.strikes >= 2 || self.cooldown_turns_remaining > 0
    }
}

