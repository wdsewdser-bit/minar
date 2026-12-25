use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{ProviderError, ProviderId, QuotaBucketId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::resolve_quota_bucket;

/// How long to wait for the structured `user_input` confirmation; a turn that was accepted has no such limit.
const DEFAULT_TRANSCRIPT_STALL_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_TRANSCRIPT_POLL_INTERVAL: Duration = Duration::from_millis(80);
/// Default max concurrent agy turn processes.
pub const DEFAULT_AGY_MAX_CONCURRENT_TURNS: usize = 16;
/// Default grace period while a tool step is ACTIVE.
pub const DEFAULT_TOOL_GRACE_PERIOD: Duration = Duration::from_secs(10);
/// Registered MCP server name for harness.
pub const HARNESS_MCP_SERVER_NAME: &str = "harness";
/// Max raw stdout sample bytes for SCHEMA_DRIFT.
pub(super) const SCHEMA_DRIFT_SAMPLE_MAX_BYTES: usize = 2048;

/// Configuration for `AgyBridge`.
#[derive(Clone, Debug)]
pub struct AgyBridgeConfig {
    /// Override context capacity by exact model ID.
    pub context_windows: std::collections::BTreeMap<String, u64>,
    /// Probe deadline and cache cooldown.
    pub usage_timeout: Duration,
    pub usage_cache_ttl: Duration,
    pub startup_timeout: Duration,
    pub idle_timeout: Duration,
    /// Output inactivity limit, combined with the (normally shorter) idle timeout.
    pub turn_timeout: Duration,
    pub agy_bin: Option<PathBuf>,
    pub agents_dir: Option<PathBuf>,
    /// Data directory that owns the agents; one without a mark is never cleaned up at startup.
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
    /// How long a resident process may take to confirm the message of the user.
    pub transcript_stall_timeout: Duration,
    /// How often `transcript_full.jsonl` is read for reasoning.
    pub transcript_poll_interval: Duration,
}

impl Default for AgyBridgeConfig {
    fn default() -> Self {
        Self {
            context_windows: std::collections::BTreeMap::new(),
            usage_timeout: Duration::from_secs(20),
            // A probe is a process that takes about 200 MB.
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
            transcript_stall_timeout: DEFAULT_TRANSCRIPT_STALL_TIMEOUT,
            transcript_poll_interval: DEFAULT_TRANSCRIPT_POLL_INTERVAL,
        }
    }
}

/// Lookup AGY capacity from unified CapabilityTable.
pub fn model_context_window(model: &str) -> u64 {
    crate::capabilities::CapabilityTable::shared().agy_wire_context_window(model)
}

/// 20 MiB handoff leaves 20% before the 25 MiB hard cap.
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

/// Per-session MCP endpoint and token passed to `agy`.
#[derive(Clone, Default)]
pub struct AgyMcpSessionEnv {
    pub catalog_id: Option<String>,
    pub tool_definitions: Arc<[Value]>,
    /// Writes the agent file without the descriptions of the tools, as an older version did when it began the
    /// conversation. The file is the start of every request, so another text would cost the cache of all of it.
    pub signatures_only: bool,
    pub endpoint: String,
    pub token: String,
    /// Cancels the running tool, but only when the process tree is really killed, not during the grace period.
    pub tool_cancel: Option<CancellationToken>,
    /// Replaces the cancel token of the running tool, once per turn.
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

/// Single quota window from `agy usage --json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: String,
}

/// One AGY quota bucket, `agy:gemini` or `agy:argon`.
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

/// Parsed AGY dual-bucket usage snapshot.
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

/// The bucket of a model: `agy:argon` for a name with `4a` or `argon`, else `agy:gemini`.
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

/// The MCP server of this installation that offers the Harness tools.
pub fn default_mcp_server_script() -> Option<PathBuf> {
    harness_process::resource("bridge/mcp/harness-tools.mjs")
}

/// The newest `agy.exe` below `%LOCALAPPDATA%\agy\bin`, or below `Packages\*\LocalCache\Local\agy\bin` of an MSIX
/// package.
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

/// Resolve `agy` binary path.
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

/// Agent directory name of a session, `harness-<session_id>`.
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
            let tells_more = ["enum", "const", "oneOf", "anyOf"].iter().any(|key| field.get(key).is_some())
                || matches!(field["type"].as_str(), Some("array" | "object"));
            if typed || tells_more {
                format!("{name}{suffix}: {}", signature_type(field))
            } else {
                format!("{name}{suffix}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn signature_type(schema: &Value) -> String {
    let word = |value: &Value| value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    // The type can be a list as well.
    if let Some(values) = schema["enum"].as_array().or_else(|| schema["type"].as_array()) {
        return values.iter().map(word).collect::<Vec<_>>().join("|");
    }
    if let Some(value) = schema.get("const") {
        return word(value);
    }
    match schema["type"].as_str() {
        Some("array") => format!("[{}]", signature_type(&schema["items"])),
        Some("object") if schema["properties"].is_object() => format!("{{{}}}", signature_fields(schema, false)),
        Some(kind) => kind.to_owned(),
        None => match variants(schema) {
            [] => "any".to_owned(),
            variants => variants.iter().map(signature_type).collect::<Vec<_>>().join(" | "),
        },
    }
}

fn variants(schema: &Value) -> &[Value] {
    schema["oneOf"].as_array().or_else(|| schema["anyOf"].as_array()).map_or(&[], Vec::as_slice)
}

/// What a tool does, and a line for each parameter that has a text. This follows the signature of the tool.
fn tool_texts(tool: &Value) -> String {
    let mut out = String::new();
    // The text of run_code has its own paragraph below the list.
    if let Some(text) =
        tool["description"].as_str().filter(|text| !text.trim().is_empty() && tool["name"] != "run_code")
    {
        out.push_str(": ");
        out.push_str(&continued(text, 4));
    }
    // The program gets no answer to this call. If it runs the calls of a reply one by one, those after it never start.
    let actions = tool["inputSchema"]["properties"]["action"]["enum"].as_array();
    if tool["name"] == "context" && actions.is_some_and(|actions| actions.iter().any(|action| action == "new")) {
        out.push_str(" Make this the last call of a reply when you ask for a new window: a call after it may not run.");
    }
    field_texts(&tool["inputSchema"], "", &mut out);
    out
}

fn field_texts(schema: &Value, path: &str, out: &mut String) {
    for (name, field) in schema["properties"].as_object().into_iter().flatten() {
        let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
        if let Some(text) = field["description"].as_str().filter(|text| !text.trim().is_empty()) {
            out.push_str(&format!("\n    - `{path}`: {}", continued(text, 6)));
        }
        field_texts(field, &path, out);
    }
    if schema["items"].is_object() {
        field_texts(&schema["items"], &format!("{path}[]"), out);
    }
    for variant in variants(schema) {
        field_texts(variant, path, out);
    }
}

/// A text of several lines as one item of a list.
fn continued(text: &str, indent: usize) -> String {
    let margin = " ".repeat(indent);
    let mut lines = text.trim().lines().map(str::trim_end);
    let first = lines.next().unwrap_or_default().to_owned();
    lines.fold(first, |text, line| if line.is_empty() { text + "\n" } else { text + "\n" + &margin + line })
}

/// The `agent.md` of a session: no built-in components, and the harness tools. The model of AGY sees nothing of what the
/// MCP server says about a tool, so their descriptions are here, unless the conversation began without them
/// (`signatures_only`). The file never lists `tools` or `mcpServers`, those would override the global registration.
pub(super) fn build_agent_markdown(
    agent_name: &str,
    system_layers: &[String],
    workspace_root: &str,
    tools: &[Value],
    signatures_only: bool,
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
        if signatures_only && harness_tools::mcp::is_mcp_tool_name(name) {
            continue;
        }
        let texts = if signatures_only { String::new() } else { tool_texts(tool) };
        out.push_str(&format!("  - `{name}({})`{texts}\n", signature_fields(&tool["inputSchema"], true)));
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

/// Writes `<agents_dir>/harness-<session_id>/agent.md`.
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

/// Removes `<agents_dir>/harness-<session_id>`.
pub fn remove_session_agent(agents_dir: &Path, session_id: &str) -> std::io::Result<()> {
    let dir = agents_dir.join(agent_name_for_session(session_id));
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// Marks the owner. Only an agent of the same data directory whose session is gone from the database may be cleaned up.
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

/// Leaves alone the agents of other data directories, of sessions still in the database, and those with no or a broken
/// mark.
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

/// Whether the `harness` entry in `~/.gemini/config/mcp_config.json` is missing or outdated.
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
    if entry.get("command").and_then(Value::as_str).map(Path::new) != Some(&*harness_process::node_bin()) {
        return true;
    }
    let Some(first_arg) = entry.get("args").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str)
    else {
        return true;
    };
    normalize_path_for_compare(Path::new(first_arg)) != normalize_path_for_compare(script_path)
}

/// Registers `harness` in the global MCP configuration if it is missing or its path changed. Other servers stay
/// untouched.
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

/// The `--settings` of one turn: every harness tool is allowed by name, never `--dangerously-skip-permissions`.
pub(super) fn build_turn_settings(tools: &[Value], extra_allow_rules: &[String]) -> String {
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

/// Arguments for one turn. `--model` must be explicit and `--print=` must stay empty.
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

/// Encode single-line NDJSON user prompt for stdin.
pub fn encode_stdin_user_message(prompt: &str) -> String {
    let mut line = serde_json::to_string(&json!({
        "event": "user",
        "message": { "content": prompt }
    }))
    .unwrap_or_else(|_| "{\"event\":\"user\",\"message\":{\"content\":\"\"}}".to_owned());
    line.push('\n');
    line
}

/// Prefix prepended on the resumed turn after user interruption.
pub fn format_interrupted_resume_prefix(last_active_tool: Option<&str>, new_prompt: &str) -> String {
    let tool = last_active_tool.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("无");
    format!("上一回合被用户中断，最后活跃工具为 {tool}，不要盲目重跑非幂等命令。\n\n{new_prompt}")
}

/// Reads the buckets `agy:gemini` and `agy:argon` from the output of `agy usage --json`.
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
            // Mark the bucket unknown on schema drift, never substitute a different window.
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

#[cfg(test)]
mod tests;
