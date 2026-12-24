//! 供应商目录、连通检测与模型能力 / Provider catalog, connectivity and model capabilities.
use crate::{
    AnthropicConfig, AnthropicProvider, ChatCompletionsConfig, ChatCompletionsProvider, RequestProvider,
    ResponsesConfig, ResponsesProvider,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// 手动添加的模型 ID，与自动拉取的 models 分开保存，刷新不会被覆盖 / Manually added model ids, kept apart from discovered `models`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_models: Vec<String>,
    /// 渠道级自定义请求 JSON（对象） / Channel-level custom request body (JSON object).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Value>,
    /// 模型级自定义请求 JSON，优先于渠道级 / Per-model custom request body; wins over channel.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_extra_body: std::collections::BTreeMap<String, Value>,
    /// false 时不调用 /models，运行时模型仅取 custom_models 与配置里的 models / When false, /models is never called; runtime models are custom_models + configured models only.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub discover_models: bool,
}

fn default_true() -> bool {
    true
}
fn is_true(v: &bool) -> bool {
    *v
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: String::new(),
            base_url: String::new(),
            api_key_env: String::new(),
            models: Vec::new(),
            custom_models: Vec::new(),
            extra_body: None,
            model_extra_body: Default::default(),
            discover_models: true,
        }
    }
}

/// Windows 用户级密钥优先，显式重检能看到重新导入的值；进程变量仅兜底。
/// Prefer refreshed Windows user credentials; inherited process values are fallback only.
pub fn user_key(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    #[cfg(windows)]
    {
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        if let Ok(out) = harness_process::command("powershell.exe")
            .env_remove("PSModulePath")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("[Console]::Write([Environment]::GetEnvironmentVariable('{name}','User'))"),
            ])
            .output()
        {
            if out.status.success() {
                if let Ok(v) = String::from_utf8(out.stdout) {
                    if !v.trim().is_empty() {
                        return Some(v);
                    }
                }
            }
        }
    }
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// List credential references without exposing values or spawning per-key processes.
pub fn user_key_names(prefix: &str) -> Vec<String> {
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Vec::new();
    }
    let mut names = Vec::new();
    #[cfg(windows)]
    {
        let script=format!("$a=@();for($i=1;$i -le 32;$i++){{$n=if($i -eq 1){{'{prefix}'}}else{{'{prefix}_'+$i}};if(-not [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($n,'User'))){{$a+=,$n}}}};[Console]::Write((ConvertTo-Json -InputObject @($a) -Compress))");
        if let Ok(out) = harness_process::command("powershell.exe")
            .env_remove("PSModulePath")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
        {
            if out.status.success() {
                names = serde_json::from_slice(&out.stdout).unwrap_or_default();
            }
        }
    }
    for i in 1..=32 {
        let n = if i == 1 { prefix.into() } else { format!("{prefix}_{i}") };
        if std::env::var(&n).ok().is_some_and(|v| !v.trim().is_empty()) && !names.contains(&n) {
            names.push(n);
        }
    }
    names
}
/// Delete only the configured local credential reference; never print its value.
pub fn delete_user_key(name: &str) -> Result<(), String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("invalid key reference".into());
    }
    #[cfg(windows)]
    {
        let status = harness_process::command("powershell.exe")
            .env_remove("PSModulePath")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("[Environment]::SetEnvironmentVariable('{name}',$null,'User')"),
            ])
            .status()
            .map_err(|_| "credential deletion failed")?;
        if !status.success() {
            return Err("credential deletion failed".into());
        }
    }
    std::env::remove_var(name);
    Ok(())
}
impl ProviderConfig {
    pub fn extra_body_set(&self) -> crate::extra_body::ExtraBody {
        crate::extra_body::ExtraBody::new(self.extra_body.clone(), self.model_extra_body.clone())
    }

    /// Save-time validation of the custom-model fields (kinds that accept them only).
    pub fn validate_custom(&self) -> bool {
        use crate::extra_body::{valid_model_id, validate_body};
        self.custom_models.iter().all(|m| valid_model_id(m))
            && self.model_extra_body.keys().all(|m| valid_model_id(m))
            && self.extra_body.iter().chain(self.model_extra_body.values()).all(validate_body)
    }

    /// Discovered/configured models plus manual ones, stable order, no duplicates.
    pub fn with_custom_models(&self, models: &[String]) -> Vec<String> {
        let mut out = models.to_vec();
        for m in &self.custom_models {
            if !out.contains(m) {
                out.push(m.clone());
            }
        }
        out
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        match (reqwest::Url::parse(&self.base_url), reqwest::Url::parse(&other.base_url)) {
            (Ok(a), Ok(b)) => a.origin() == b.origin(),
            _ => false,
        }
    }

    /// The stable developer prefix is on unless the server process sets the variable to 0;
    /// this is not a saved provider field.
    pub fn responses_config(&self, api_key: String) -> ResponsesConfig {
        let enabled = std::env::var("HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX").map_or(true, |value| value.trim() != "0");
        self.responses_config_with_opt_in(api_key, enabled)
    }

    fn responses_config_with_opt_in(&self, api_key: String, enabled: bool) -> ResponsesConfig {
        ResponsesConfig {
            base_url: self.base_url.clone(),
            api_key: Some(api_key),
            stable_developer_prefix: enabled
                && self.kind == "responses"
                && self.id != "chatgpt"
                && crate::responses::is_official_responses_endpoint(&self.base_url),
            extra_body: self.extra_body_set(),
            ..ResponsesConfig::default()
        }
    }
}

pub fn assemble(p: &ProviderConfig) -> Option<Arc<dyn RequestProvider>> {
    assemble_with_key(p, user_key(&p.api_key_env)?)
}

pub fn assemble_with_key(p: &ProviderConfig, key: String) -> Option<Arc<dyn RequestProvider>> {
    assemble_with_images(p, key, None)
}

/// Assemble a native adapter; pass the store-backed resolver so image blobs can be sent.
pub fn assemble_with_images(
    p: &ProviderConfig,
    key: String,
    images: Option<Arc<dyn crate::ImageResolver>>,
) -> Option<Arc<dyn RequestProvider>> {
    match p.kind.as_str() {
        "anthropic" => {
            let mut c = AnthropicConfig::default();
            c.base_url = p.base_url.clone();
            c.api_key = Some(key);
            c.extra_body = p.extra_body_set();
            let mut a = AnthropicProvider::new(c);
            if let Some(r) = images {
                a = a.with_image_resolver(r);
            }
            Some(Arc::new(a))
        }
        "responses" => {
            let mut a = ResponsesProvider::new(p.responses_config(key));
            if let Some(r) = images {
                a = a.with_image_resolver(r);
            }
            Some(Arc::new(a))
        }
        "chat_completions" | "deepseek" => {
            let mut c =
                if p.kind == "deepseek" { ChatCompletionsConfig::deepseek() } else { ChatCompletionsConfig::openai() };
            c.base_url = p.base_url.clone();
            c.api_key = Some(key);
            c.extra_body = p.extra_body_set();
            let mut a = ChatCompletionsProvider::new(c);
            if let Some(r) = images {
                a = a.with_image_resolver(r);
            }
            Some(Arc::new(a))
        }
        _ => None,
    }
}

pub fn models_url(p: &ProviderConfig) -> String {
    if p.kind == "anthropic" {
        return crate::anthropic::endpoint(&p.base_url, "models");
    }
    let base = p.base_url.trim_end_matches('/');
    if p.kind == "deepseek" || base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

const CLI_PROBE_TIMEOUT: &str = "CLI 检测超时，请检查安装和登录 / CLI check timed out; check installation and login";

struct CliProbeOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
}

#[cfg(windows)]
async fn probe_cli(command: std::process::Command, timeout: Duration) -> Result<CliProbeOutput, String> {
    // The blocking supervisor owns the deadline, process tree and wait; timing out
    // the JoinHandle would leave the subprocess running.
    let outcome = tokio::task::spawn_blocking(move || {
        let config = harness_tools::ProcessTreeRunConfig { timeout, ..Default::default() };
        harness_tools::run_command_in_job(command, config, &harness_tools::CancelToken::new(), None)
    })
    .await
    .map_err(|_| "CLI 检测任务失败 / CLI check task failed")?
    .map_err(|_| "CLI 启动失败 / CLI failed to start")?;
    if outcome.cleanup_incomplete {
        let reason = if outcome.status == harness_tools::ProcessTreeStatus::TimedOut {
            CLI_PROBE_TIMEOUT
        } else {
            "CLI 检测失败 / CLI check failed"
        };
        return Err(format!("{reason}；进程树清理未确认 / Process-tree cleanup unconfirmed"));
    }
    let status = outcome.exit_status.ok_or(CLI_PROBE_TIMEOUT)?;
    Ok(CliProbeOutput { status, stdout: outcome.stdout.raw })
}

#[cfg(not(windows))]
async fn probe_cli(command: std::process::Command, timeout: Duration) -> Result<CliProbeOutput, String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let mut child = tokio::process::Command::from(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "CLI 启动失败 / CLI failed to start")?;
    let mut pipe = child.stdout.take().expect("piped stdout");
    let mut stdout = Vec::new();
    // Include output collection in the deadline: descendants may inherit stdout.
    let output =
        tokio::time::timeout(timeout, async { tokio::try_join!(child.wait(), pipe.read_to_end(&mut stdout)) }).await;
    if let Ok(Ok((status, _))) = output {
        return Ok(CliProbeOutput { status, stdout });
    }
    let _ = child.start_kill();
    child.wait().await.map_err(|_| "CLI 进程回收失败 / Failed to reap CLI process")?;
    match output {
        Err(_) => Err(CLI_PROBE_TIMEOUT.into()),
        _ => Err("读取 CLI 输出失败 / Failed to read CLI output".into()),
    }
}

async fn cli(program: &str, args: &[&str], channel: crate::ClaudeChannel, timeout: Duration) -> Result<String, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = harness_process::command("cmd.exe");
        c.args(["/D", "/C", program]);
        c
    } else {
        harness_process::command(program)
    };
    if channel == crate::ClaudeChannel::SdkHarness {
        cmd.env("CLAUDE_CODE_ENTRYPOINT", "harness");
    }
    cmd.args(args);
    let out = probe_cli(cmd, timeout).await?;
    if !out.status.success() {
        return Err(format!("{program} 未登录或命令失败，请运行 {program} auth login / Login or CLI check failed"));
    }
    String::from_utf8(out.stdout).map_err(|_| "CLI 输出不是 UTF-8 / Invalid CLI output".into())
}

pub use crate::capabilities::{CLAUDE_FALLBACK, CLAUDE_KNOWN_AVAILABLE};
pub fn merge_claude_models(mut discovered: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut supplemental = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    discovered.retain(|id| seen.insert(id.clone()));
    for id in CLAUDE_KNOWN_AVAILABLE.iter() {
        if seen.insert((*id).to_owned()) {
            discovered.push((*id).to_owned());
            supplemental.push((*id).to_owned());
        }
    }
    (discovered, supplemental)
}
pub fn discovered_claude_models(raw: &Value) -> Vec<String> {
    let mut models = Vec::new();
    for model in raw.as_array().into_iter().flatten() {
        if let Some(id) = model["resolvedModel"].as_str().or_else(|| model["value"].as_str()) {
            if id != "default" && !models.iter().any(|v| v == id) {
                models.push(id.to_owned());
            }
        }
    }
    models
}
/// The script of the Claude bridge that answers questions about models and login.
fn claude_models_command(channel: crate::ClaudeChannel) -> Result<std::process::Command, String> {
    let script =
        harness_process::resource("bridge/claude/models.mjs").ok_or("安装目录里没有 bridge/claude/models.mjs")?;
    let mut command = harness_process::command(harness_process::node_bin());
    command.arg(script).env("HARNESS_CLAUDE_CHANNEL", channel.as_str());
    Ok(command)
}
async fn claude_models(channel: crate::ClaudeChannel) -> Result<(Vec<String>, Value), String> {
    let mut command = claude_models_command(channel)?;
    // Subscription discovery must not inherit the caller's unrelated native API overrides.
    for key in [
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
    ] {
        command.env_remove(key);
    }
    let output = probe_cli(command, Duration::from_secs(15)).await?;
    if !output.status.success() {
        return Err("SDK模型发现失败".into());
    }
    let raw: Value = serde_json::from_slice(&output.stdout).map_err(|_| "SDK模型列表格式错误")?;
    let models = discovered_claude_models(&raw);
    let mut capabilities = serde_json::Map::new();
    for entry in raw.as_array().into_iter().flatten() {
        if let Some(id) = entry["resolvedModel"].as_str() {
            capabilities.insert(id.trim_end_matches("[1m]").to_owned(),json!({"supports_effort":entry["supportsEffort"],"effort_levels":entry["supportedEffortLevels"],"adaptive":entry["supportsAdaptiveThinking"]}));
        }
    }
    if models.is_empty() {
        Err("SDK模型列表为空".into())
    } else {
        Ok((models, Value::Object(capabilities)))
    }
}
pub fn agy_login_reason(version_ok: bool, credentials: bool, timed_out: bool) -> Option<&'static str> {
    if timed_out {
        Some("AGY 版本检测超时 / AGY version check timed out")
    } else if !version_ok {
        Some("AGY 未安装或版本检测失败 / AGY unavailable")
    } else if !credentials {
        Some("AGY 登录凭证不存在，请运行 agy login / AGY credentials missing")
    } else {
        None
    }
}
fn agy_credentials_exist() -> bool {
    let mut paths = Vec::new();
    if let Some(home) = harness_process::user_home() {
        for suffix in [
            ".gemini/oauth_creds.json",
            ".config/agy/auth.json",
            ".gemini/antigravity-cli/auth.json",
            "AppData/Roaming/Antigravity/credential-user-scope",
        ] {
            paths.push(home.join(suffix));
        }
    }
    paths.into_iter().any(|p| p.is_file())
}
/// AGY 聊天模型家族：`gemini-4-<family>-<effort>` 或新命名的 `gemini-<family>-<effort>`（如 `gemini-helium-high`）。
/// 排除 Argon、编排器（`gemini-pro-orchestrator*`）和带版本号的其他 Gemini（如 `gemini-3.8-flash-*`）。
/// AGY chat model families: `gemini-4-<family>-<effort>` or the newer `gemini-<family>-<effort>`.
pub fn is_agy_family_model(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("gemini-") else { return false };
    let rest = rest.strip_prefix("4-").unwrap_or(rest);
    let Some((family, effort)) = rest.split_once('-') else { return false };
    !family.is_empty()
        && family != "argon"
        && family.chars().all(|c| c.is_ascii_lowercase())
        && matches!(effort, "low" | "medium" | "high" | "xhigh")
}

/// 解析 `agy models` 输出，仅保留 AGY 聊天模型家族（见 [`is_agy_family_model`]）并去重保序。
/// Parse `agy models` output (`<id>\t<display_name>`), keeping only AGY chat model families.
pub fn parse_agy_models_output(raw: &str) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut ids = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = trimmed.split('\t').next().unwrap_or("").split_whitespace().next().unwrap_or("").trim();
        if is_agy_family_model(id) && seen.insert(id.to_owned()) {
            ids.push(id.to_owned());
        }
    }
    ids
}

/// 将新发现的 AGY 模型合并进现有配置列表，去重保序、不丢失已有项。
pub fn merge_agy_models(existing: &[String], discovered: &[String]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut merged = Vec::new();
    for id in existing.iter().chain(discovered.iter()) {
        if !id.is_empty() && !id.starts_with("gemini-4-argon-") && seen.insert(id.clone()) {
            merged.push(id.clone());
        }
    }
    merged
}

#[cfg(test)]
fn parse_agy_models_command_result(
    output: Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed>,
) -> Result<Vec<String>, String> {
    match output {
        Err(_) => Err("AGY 模型列表拉取超时，请检查 AGY 服务或网络 / AGY model discovery timed out".into()),
        Ok(Err(e)) => Err(format!("AGY 不可用，无法执行 agy models：{e} / AGY unavailable")),
        Ok(Ok(out)) if !out.status.success() => {
            let code = out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "unknown".into());
            Err(format!("AGY 不可用，agy models 执行失败（退出码 {code}）/ AGY models command failed"))
        }
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let models = parse_agy_models_output(&stdout);
            if models.is_empty() {
                Err("AGY 模型列表为空，未发现 gemini-4 模型，已保留现有列表 / Empty AGY model list".into())
            } else {
                Ok(models)
            }
        }
    }
}

/// 执行 `agy models` 拉取 AGY 聊天模型 ID（仅在手动重新检测时调用）。
pub async fn discover_agy_models() -> Result<Vec<String>, String> {
    let mut command = harness_process::command(crate::agy_bridge::resolve_agy_bin(None));
    command.arg("models");
    match probe_cli(command, Duration::from_secs(20)).await {
        Err(reason) if reason.contains("超时") => {
            Err("AGY 模型列表拉取超时，请检查 AGY 服务或网络 / AGY model discovery timed out".into())
        }
        Err(reason) => Err(format!("AGY 不可用，无法执行 agy models：{reason} / AGY unavailable")),
        Ok(out) if !out.status.success() => {
            let code = out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "unknown".into());
            Err(format!("AGY 不可用，agy models 执行失败（退出码 {code}）/ AGY models command failed"))
        }
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let models = parse_agy_models_output(&stdout);
            if models.is_empty() {
                Err("AGY 模型列表为空，未发现 gemini-4 模型，已保留现有列表 / Empty AGY model list".into())
            } else {
                Ok(models)
            }
        }
    }
}

pub async fn inspect(p: &ProviderConfig) -> Value {
    inspect_with_clock(p, &harness_types::SystemClock).await
}

pub async fn inspect_with_clock(p: &ProviderConfig, clock: &dyn harness_types::Clock) -> Value {
    inspect_with_clock_options(p, clock, false, crate::ClaudeChannel::default()).await
}

/// 重新检测入口：对 AGY 额外执行 `agy models` 拉取最新模型列表。
pub async fn inspect_recheck_with_clock(p: &ProviderConfig, clock: &dyn harness_types::Clock) -> Value {
    inspect_with_clock_options(p, clock, true, crate::ClaudeChannel::default()).await
}

// Resolve from the same origin, never a redirected host or a user-supplied URL.
fn anthropic_fallbacks(p: &ProviderConfig) -> Vec<String> {
    let Ok(base) = reqwest::Url::parse(&p.base_url) else { return vec![] };
    let primary = reqwest::Url::parse(&models_url(p)).ok();
    ["/v1/models", "/models"]
        .into_iter()
        .filter_map(|suffix| base.join(suffix).ok())
        .filter(|url| Some(url) != primary.as_ref())
        .map(String::from)
        .collect()
}

pub async fn inspect_with_clock_options(
    p: &ProviderConfig,
    clock: &dyn harness_types::Clock,
    discover_agy: bool,
    channel: crate::ClaudeChannel,
) -> Value {
    inspect_with_key(p, clock, discover_agy, channel, user_key(&p.api_key_env)).await
}

pub async fn inspect_with_key(
    p: &ProviderConfig,
    clock: &dyn harness_types::Clock,
    discover_agy: bool,
    channel: crate::ClaudeChannel,
    key: Option<String>,
) -> Value {
    let checked = clock.now_ms();
    let mut result = json!({"provider_id":p.id,"kind":p.kind,"base_url":p.base_url,"api_key_env":p.api_key_env,"models":p.with_custom_models(&p.models),"available":false,"connectivity":"unchecked","conversation_status":"unavailable","checked_at_ms":checked,"models_source":"fallback","models_error":null,"account":null,"key_set":false});
    if !p.custom_models.is_empty() {
        result["custom_models"] = json!(p.custom_models);
    }
    // Echoed for the editor only; the UI warns not to put credentials in custom parameters.
    if let Some(b) = &p.extra_body {
        result["extra_body"] = b.clone();
    }
    if !p.model_extra_body.is_empty() {
        result["model_extra_body"] = json!(p.model_extra_body);
    }
    if p.kind == "agy" {
        let mut command = harness_process::command(crate::agy_bridge::resolve_agy_bin(None));
        command.arg("--version");
        let mut probe = probe_cli(command, Duration::from_secs(5)).await;
        if probe.as_ref().err().is_some_and(|e| e.contains("超时")) {
            // Startup/hot-switch load can stall a cold CLI start; retry once with a longer budget.
            let mut retry = harness_process::command(crate::agy_bridge::resolve_agy_bin(None));
            retry.arg("--version");
            probe = probe_cli(retry, Duration::from_secs(20)).await;
        }
        let timed_out = probe.as_ref().err().is_some_and(|e| e.contains("超时"));
        let version_ok = probe.as_ref().is_ok_and(|o| o.status.success());
        if let Some(reason) = agy_login_reason(version_ok, agy_credentials_exist(), timed_out) {
            result["reason"] = json!(reason);
            // A timed-out probe is inconclusive, not a confirmed outage.
            if timed_out {
                result["transient"] = json!(true);
            }
            if discover_agy {
                result["models_error"] = json!(reason);
            }
        } else {
            result["available"] = json!(true);
            result["connectivity"] = json!("reachable");
            result["conversation_status"] = json!("ready");
            result["key_set"] = json!(true);
            result["reason"] = json!("AGY 已安装且登录凭证存在 / Version and credentials present");
            result["models_source"] = json!("builtin");
            if discover_agy {
                match discover_agy_models().await {
                    Ok(discovered) => {
                        let merged = merge_agy_models(&p.models, &discovered);
                        result["reason"] = json!(format!(
                            "AGY 已安装且登录凭证存在，已同步 {} 个模型 / Version, credentials and {} models present",
                            merged.len(),
                            merged.len()
                        ));
                        result["models"] = json!(merged);
                        result["models_source"] = json!("discovered");
                        result["models_error"] = Value::Null;
                    }
                    Err(err) => {
                        // 失败时保留现有模型列表，不清空，并上报中文错误 / Keep existing models on failure.
                        result["models_error"] = json!(err);
                        result["reason"] = json!(format!("AGY 模型列表刷新失败：{err}"));
                    }
                }
            }
        }
        return result;
    }
    if p.kind.starts_with("claude") && channel == crate::ClaudeChannel::InteractiveCli {
        let answer = match claude_models_command(channel) {
            Ok(mut command) => {
                command.arg("--interactive-status");
                probe_cli(command, Duration::from_secs(12)).await
            }
            Err(reason) => Err(reason),
        };
        let status = answer
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
            .unwrap_or(Value::Null);
        let available = status["available"] == true;
        result["models"] = json!(&*CLAUDE_FALLBACK);
        result["models_error"] = json!("交互式 CLI 不支持动态模型发现；显示静态清单，未调用 SDK");
        result["available"] = json!(available);
        result["key_set"] = json!(available);
        result["connectivity"] = json!(if available { "reachable" } else { "unchecked" });
        result["conversation_status"] = json!(if available { "ready" } else { "unavailable" });
        result["reason"] = json!(status["reason"].as_str().unwrap_or(if available {
            "独立 CLI 配置已登录（实验）"
        } else {
            "交互式 CLI 自检失败或超时"
        }));
        return result;
    }
    if p.kind.starts_with("claude") {
        match cli("claude", &["auth", "status"], channel, Duration::from_secs(12)).await {
            Ok(raw) => {
                let status: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                if status["loggedIn"] != true {
                    result["reason"] = json!("Claude 未登录，请运行 claude auth login / Claude not logged in");
                    return result;
                }
                result["account"] =
                    status.get("email").cloned().unwrap_or(json!("Claude 订阅已登录 / Subscription authenticated"));
                match claude_models(channel).await {
                    Ok((models, capabilities)) => {
                        result["models"] = json!(models);
                        result["thinking_capabilities"] = capabilities;
                        result["models_source"] = json!("sdk");
                    }
                    Err(reason) => {
                        result["models"] = json!(&*CLAUDE_FALLBACK);
                        result["models_source"] = json!("fallback");
                        result["models_error"] = json!(format!("回退列表：{reason}"));
                    }
                }
                let (models, supplemental) =
                    merge_claude_models(serde_json::from_value(result["models"].clone()).unwrap_or_default());
                result["models"] = json!(models);
                result["models_supplemental"] = json!(supplemental);
                result["available"] = json!(true);
                result["connectivity"] = json!("reachable");
                result["conversation_status"] = json!("ready");
                result["key_set"] = json!(true);
                result["reason"] = json!("已登录 / Authenticated");
            }
            Err(reason) => result["reason"] = json!(reason),
        }
        return result;
    }
    result["key_source"] = json!(if p.api_key_env.is_empty() { "direct" } else { "env" });
    let Some(key) = key else {
        result["reason"] = if p.api_key_env.is_empty() {
            json!("本机密钥未设置或无法读取，请重新填写密钥")
        } else {
            json!(format!("缺密钥：请导入或设置 {} / Missing key environment variable", p.api_key_env))
        };
        return result;
    };
    result["key_set"] = json!(true);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(_) => return result,
    };
    if !p.discover_models {
        // Connectivity only: an unauthenticated HEAD to the base URL (no key sent, no /models request).
        result["discover_models"] = json!(false);
        result["models_source"] = json!("config");
        match client.head(&p.base_url).send().await {
            Ok(resp) if resp.status().is_server_error() => {
                result["connectivity"] = json!("reachable");
                result["available"] = json!(false);
                result["reason"] = json!(format!(
                    "上游服务异常（HTTP {}），请检查地址或上游状态 / Upstream server error ({})",
                    resp.status().as_u16(),
                    resp.status().as_u16()
                ));
            }
            Ok(_) => {
                result["connectivity"] = json!("reachable");
                result["available"] = json!(true);
                result["conversation_status"] = json!("unverified");
                result["reason"] = json!(
                    "可连通（已关闭自动获取模型列表），对话权限待首次真实对话验证 / Reachable; model discovery is off"
                );
            }
            Err(_) => {
                result["connectivity"] = json!("unreachable");
                result["reason"] = json!("连通检测失败，请检查地址或网络 / Connectivity check failed");
            }
        }
        return result;
    }
    let mut url = models_url(p);
    let request = |url: &str, fallback: bool| {
        let mut req = client.get(url);
        if p.kind == "anthropic" {
            req = req.header("x-api-key", &key).header("anthropic-version", "2023-06-01");
        }
        if fallback || p.kind != "anthropic" {
            req = req.bearer_auth(&key);
        }
        req
    };
    let mut response = request(&url, false).send().await;
    let mut fallback = false;
    if p.kind == "anthropic" && response.as_ref().is_ok_and(|r| r.status() == 404) {
        for candidate in anthropic_fallbacks(p) {
            url = candidate;
            fallback = true;
            response = request(&url, true).send().await;
            if response.as_ref().is_ok_and(|r| r.status().is_success()) {
                break;
            }
        }
    }
    match response {
        Ok(response) => {
            result["connectivity"] = json!("reachable");
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            if status.is_success() {
                result["available"] = json!(true);
                result["conversation_status"] = json!("unverified");
                result["reason"]=json!("可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn");
                let mut page: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let mut data = page["data"].as_array().cloned().unwrap_or_default();
                if p.kind == "anthropic" {
                    let mut cursors = std::collections::HashSet::new();
                    while page["has_more"] == true {
                        let Some(cursor) = page["last_id"].as_str().filter(|id| !id.is_empty()) else {
                            result["models_error"] =
                                json!("Anthropic 模型目录不完整：缺少分页游标 / Missing pagination cursor");
                            break;
                        };
                        if cursors.len() >= 9 || !cursors.insert(cursor.to_owned()) {
                            result["models_error"] = json!(
                                "Anthropic 模型目录不完整：已达分页上限或游标重复 / Page limit or repeated cursor"
                            );
                            break;
                        }
                        let next = async {
                            let response = request(&url, fallback)
                                .query(&[("after_id", cursor)])
                                .send()
                                .await?
                                .error_for_status()?;
                            response.json::<Value>().await
                        }
                        .await;
                        match next {
                            Ok(next) if next["data"].is_array() => {
                                data.extend(next["data"].as_array().into_iter().flatten().cloned());
                                page = next;
                            }
                            _ => {
                                result["models_error"] =
                                    json!("Anthropic 模型目录不完整：续页失败 / Could not load next page");
                                break;
                            }
                        }
                    }
                }
                data.retain(|m| {
                    m["id"].as_str().is_some_and(|id| !id.trim().is_empty() && !id.contains(&key))
                        && !["name", "display_name"]
                            .iter()
                            .any(|field| m[*field].as_str().is_some_and(|v| v.contains(&key)))
                });
                let models: Vec<_> = data.iter().filter_map(|m| m["id"].as_str()).map(str::to_owned).collect();
                let dyn_caps = extract_api_model_capabilities(&Value::Array(data));
                if !dyn_caps.is_empty() {
                    result["model_capabilities"] = json!(dyn_caps);
                }
                if models.is_empty() {
                    result["models_error"] = json!("模型列表为空或格式不支持 / Empty or unsupported model list");
                    result["reason"] = json!("未取得模型列表，无法自动选模；可用已配置模型发起对话验证权限");
                } else {
                    result["models"] = json!(p.with_custom_models(&models));
                    result["models_source"] = json!("api");
                }
            } else if p.kind == "anthropic" && status == 404 {
                result["available"] = json!(true);
                result["conversation_status"] = json!("unverified");
                result["models_error"] = json!("模型列表接口未找到（404），已尝试同一站点根路径的兼容接口");
                result["reason"] = json!("模型列表接口未找到，无法自动选模；对话权限待首次真实请求验证");
            } else {
                let summary: String = body.replace(&key, "[REDACTED]").chars().take(400).collect();
                result["reason"] = json!(format!(
                    "连通检测失败（{}），请检查地址、密钥或上游状态 / Check URL, key and upstream",
                    status.as_u16()
                ));
                result["models_error"] = json!(summary);
            }
        }
        Err(e) => {
            result["connectivity"] = json!("unreachable");
            result["reason"] = json!(if p.id == "workbuddy" {
                "不可用：workbuddy 桥接未启动 / Unavailable: workbuddy bridge is not running"
            } else if e.is_timeout() {
                "连接超时，请启动本地桥接或检查网络 / Timeout; start local bridge or check network"
            } else {
                "连接失败，请启动本地桥接或检查地址 / Connection failed; check bridge and URL"
            });
            result["models_error"] = json!("未取得模型列表 / Model discovery failed");
        }
    }
    result
}

/// 从动态 /v1/models 响应提取可选能力元数据 / Extract optional dynamic capabilities from /v1/models.
pub fn extract_api_model_capabilities(
    data: &Value,
) -> std::collections::BTreeMap<String, crate::capabilities::DynamicModelCapabilities> {
    use harness_types::ThinkingLevel;
    let mut out = std::collections::BTreeMap::new();
    for item in data.as_array().into_iter().flatten() {
        let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut caps = crate::capabilities::DynamicModelCapabilities::default();
        let mut any = false;
        if let Some(name) =
            item["display_name"].as_str().or_else(|| item["name"].as_str()).filter(|s| !s.trim().is_empty())
        {
            caps.display_name = Some(name.to_owned());
            any = true;
        }
        if let Some(cw) = item["context_window"]
            .as_u64()
            .or_else(|| item["context_length"].as_u64())
            .or_else(|| item["max_context_length"].as_u64())
            .filter(|&n| n > 0)
        {
            caps.context_window = Some(cw);
            any = true;
        }
        if let Some(mot) =
            item["max_output_tokens"].as_u64().or_else(|| item["max_completion_tokens"].as_u64()).filter(|&n| n > 0)
        {
            caps.max_output_tokens = Some(mot);
            any = true;
        }
        if let Some(vis) = item["supports_vision"].as_bool().or_else(|| item["vision"].as_bool()) {
            caps.supports_vision = Some(vis);
            any = true;
        } else if let Some(mods) = item["input_modalities"].as_array() {
            caps.supports_vision = Some(mods.iter().any(|m| m.as_str() == Some("image")));
            any = true;
        }
        if let Some(ttl) = item["default_cache_ttl_secs"].as_u64().or_else(|| item["cache_ttl_secs"].as_u64()) {
            caps.default_cache_ttl_secs = Some(ttl);
            any = true;
        }
        let effort = &item["effort"];
        if let Some(levels) = effort["supported_levels"]
            .as_array()
            .or_else(|| item["supported_thinking_levels"].as_array())
            .or_else(|| item["reasoning_efforts"].as_array())
            .or_else(|| item["effort_levels"].as_array())
        {
            let mut parsed: Vec<ThinkingLevel> = levels
                .iter()
                .filter_map(|v| {
                    let s = v.as_str()?;
                    serde_json::from_value::<ThinkingLevel>(json!(if s == "none" { "off" } else { s })).ok()
                })
                .collect();
            parsed.retain(|level| *level != ThinkingLevel::Persistent);
            if !parsed.is_empty() {
                if id.to_ascii_lowercase().contains("deepseek") && !parsed.contains(&ThinkingLevel::Off) {
                    parsed.insert(0, ThinkingLevel::Off);
                }
                caps.supported_thinking_levels = Some(parsed);
                any = true;
            }
        }
        if let Some(dt) = effort["default_level"]
            .as_str()
            .or_else(|| item["default_thinking"].as_str())
            .and_then(|s| serde_json::from_value::<ThinkingLevel>(json!(if s == "none" { "off" } else { s })).ok())
        {
            caps.default_thinking = Some(dt);
            any = true;
        }
        let price_obj = item.get("prices").or_else(|| item.get("pricing"));
        if let Some(po) = price_obj.and_then(Value::as_object) {
            let inp = po.get("input").or_else(|| po.get("prompt")).and_then(Value::as_f64);
            let outp = po.get("output").or_else(|| po.get("completion")).and_then(Value::as_f64);
            if let (Some(i), Some(o)) = (inp, outp) {
                let mut tp = crate::prefetch_cost::TokenPrices::from_io(i, o);
                if let Some(cr) = po.get("cache_read").and_then(Value::as_f64) {
                    tp.cache_read = cr;
                }
                if let Some(cw5) = po.get("cache_write_5m").and_then(Value::as_f64) {
                    tp.cache_write_5m = cw5;
                }
                if let Some(cw1) = po.get("cache_write_1h").and_then(Value::as_f64) {
                    tp.cache_write_1h = cw1;
                }
                if tp.valid() {
                    caps.prices = Some(tp);
                    any = true;
                }
            }
        }
        if any {
            out.insert(id.to_owned(), caps);
        }
    }
    out
}

/// AGY 从统一能力表推导实际传输模型 ID / Expand AGY wire model ID via unified CapabilityTable.
pub fn agy_model(model: &str, thinking: harness_types::ThinkingLevel) -> String {
    crate::capabilities::CapabilityTable::shared().expand_model("agy", "agy", model, thinking)
}

#[cfg(test)]
mod tests {
    #[test]
    fn discover_models_defaults_on_and_round_trips() {
        let old: ProviderConfig =
            serde_json::from_str(r#"{"id":"a","kind":"responses","base_url":"https://x.test"}"#).unwrap();
        assert!(old.discover_models);
        assert!(ProviderConfig::default().discover_models);
        assert!(!serde_json::to_string(&old).unwrap().contains("discover_models"));
        let mut off = old.clone();
        off.discover_models = false;
        let text = serde_json::to_string(&off).unwrap();
        assert!(text.contains("\"discover_models\":false"));
        assert!(!serde_json::from_str::<ProviderConfig>(&text).unwrap().discover_models);
    }

    #[test]
    fn custom_fields_round_trip_and_old_config_still_reads() {
        let old: ProviderConfig =
            serde_json::from_str(r#"{"id":"a","kind":"responses","base_url":"https://x.test","models":["m"]}"#)
                .unwrap();
        assert!(old.custom_models.is_empty() && old.extra_body.is_none() && old.model_extra_body.is_empty());
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("custom_models") && !text.contains("extra_body"));
        let mut p = old.clone();
        p.custom_models = vec!["@preset/dsk".into(), "deepseek/deepseek-v4:floor".into()];
        p.extra_body = Some(json!({"provider":{"order":["fireworks"]}}));
        p.model_extra_body.insert("@preset/dsk".into(), json!({"service_tier":"flex"}));
        assert!(p.validate_custom());
        let back: ProviderConfig = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.custom_models, p.custom_models);
        assert_eq!(back.extra_body, p.extra_body);
        assert_eq!(back.model_extra_body, p.model_extra_body);
        assert_eq!(
            p.with_custom_models(&["m".into(), "@preset/dsk".into()]),
            vec!["m", "@preset/dsk", "deepseek/deepseek-v4:floor"]
        );
        p.extra_body = Some(json!([1]));
        assert!(!p.validate_custom());
    }

    #[test]
    fn stable_developer_prefix_local_config_does_not_opt_in_non_api_routes() {
        let mut provider = ProviderConfig {
            id: "direct".into(),
            kind: "responses".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key_env: "FIXTURE_KEY_NAME".into(),
            models: vec![],
            ..Default::default()
        };
        assert!(!provider.responses_config_with_opt_in("fixture".into(), false).stable_developer_prefix);
        assert!(provider.responses_config_with_opt_in("fixture".into(), true).stable_developer_prefix);
        provider.kind = "chat_completions".into();
        assert!(!provider.responses_config_with_opt_in("fixture".into(), true).stable_developer_prefix);
        provider.kind = "responses".into();
        provider.base_url = "https://moyuu.example/v1".into();
        assert!(!provider.responses_config_with_opt_in("fixture".into(), true).stable_developer_prefix);
    }

    // Re-enter this test binary as a fake CLI, without replacing PATH or touching
    // the developer's Claude installation. On Windows it spawns a descendant too.
    fn fake_cli_command() -> std::process::Command {
        let mut command = harness_process::command(std::env::current_exe().unwrap());
        command.args(["--exact", "catalog::tests::fake_cli_process", "--nocapture"]);
        command
    }

    #[test]
    fn fake_cli_process() {
        let Some(mode) = std::env::var_os("HARNESS_CATALOG_FAKE_CLI") else {
            return;
        };
        if mode == "descendant" {
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        let pids = std::process::id().to_string();
        #[cfg(windows)]
        let _descendant = {
            let child = fake_cli_command().env("HARNESS_CATALOG_FAKE_CLI", "descendant").spawn().unwrap();
            child
        };
        #[cfg(windows)]
        let pids = format!("{pids} {}", _descendant.id());
        std::fs::write(mode, pids).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    #[tokio::test]
    async fn cli_probe_timeout_reaps_fake_cli_and_windows_descendant() {
        let path = std::env::temp_dir().join(format!(
            "minar-cli-probe-{}-{}.pids",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let mut command = fake_cli_command();
        command.env("HARNESS_CATALOG_FAKE_CLI", &path);
        let outcome = probe_cli(command, Duration::from_secs(3)).await;
        let pids = std::fs::read_to_string(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(outcome.err().as_deref(), Some(CLI_PROBE_TIMEOUT));
        let pids: Vec<u32> =
            pids.expect("fake CLI must have started").split_whitespace().map(|pid| pid.parse().unwrap()).collect();
        assert_eq!(pids.len(), if cfg!(windows) { 2 } else { 1 });
        for pid in pids {
            #[cfg(windows)]
            let alive = harness_tools::is_process_alive(pid);
            #[cfg(not(windows))]
            let alive = harness_process::command("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(!alive, "probe returned before PID {pid} exited");
        }
    }

    #[tokio::test]
    async fn anthropic_missing_directory_does_not_disable_configured_model() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for path in ["/proxy/anthropic/v1/models", "/v1/models", "/models"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                assert!(request.starts_with(format!("GET {path} ").as_bytes()));
                stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        let p = ProviderConfig {
            id: "fixture".into(),
            kind: "anthropic".into(),
            base_url: format!("http://{addr}/proxy/anthropic"),
            api_key_env: String::new(),
            models: vec!["saved-model".into()],
            ..Default::default()
        };
        let state = inspect_with_key(
            &p,
            &harness_types::SystemClock,
            false,
            Default::default(),
            Some("fixture-api-key".into()),
        )
        .await;
        assert_eq!(state["available"], true);
        assert_eq!(state["conversation_status"], "unverified");
        assert_eq!(state["models"], json!(["saved-model"]));
        assert!(state["reason"].as_str().unwrap().contains("模型列表"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn anthropic_directory_follows_cursor_and_reports_partial_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for second_ok in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for (path, status, body) in [
                    ("/v1/models", "200 OK", r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"cursor-1"}"#),
                    (
                        "/v1/models?after_id=cursor-1",
                        if second_ok { "200 OK" } else { "500 Error" },
                        r#"{"data":[{"id":"second"}],"has_more":false}"#,
                    ),
                ] {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                    }
                    let request = String::from_utf8(request).unwrap();
                    assert!(request.starts_with(&format!("GET {path} ")));
                    assert!(request.contains("anthropic-version: 2023-06-01"));
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            let p = ProviderConfig {
                id: "fixture".into(),
                kind: "anthropic".into(),
                base_url: format!("http://{addr}"),
                api_key_env: "PATH".into(),
                models: vec![],
                ..Default::default()
            };
            let result = tokio::time::timeout(Duration::from_secs(30), inspect(&p)).await.unwrap();
            assert_eq!(result["models"], if second_ok { json!(["first", "second"]) } else { json!(["first"]) });
            assert_eq!(result["models_error"].is_null(), second_ok);
            tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn native_discovery_fetches_models_and_reports_missing_key() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0; 8192];
            let n = s.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            assert!(request.starts_with("GET /v1/models "));
            let body = r#"{"data":[{"id":"fixture-flash"}]}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                .unwrap();
        });
        let mut p = ProviderConfig {
            id: "fixture".into(),
            kind: "chat_completions".into(),
            base_url: format!("http://{addr}"),
            api_key_env: "PATH".into(),
            models: vec![],
            ..Default::default()
        };
        let ready = inspect(&p).await;
        worker.join().unwrap();
        assert_eq!(ready["available"], true);
        assert_eq!(ready["models"][0], "fixture-flash");
        assert_eq!(ready["models_source"], "api");
        p.api_key_env = "HARNESS_MISSING_FIXTURE_W16D".into();
        let missing = inspect(&p).await;
        assert_eq!(missing["available"], false);
        assert!(missing["reason"].as_str().unwrap().contains("HARNESS_MISSING_FIXTURE_W16D"));
    }

    use super::*;
    #[tokio::test]
    async fn r2_workbuddy_unlistening_bridge_has_specific_reason() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let p = ProviderConfig {
            id: "workbuddy".into(),
            kind: "chat_completions".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key_env: "PATH".into(),
            models: vec!["deepseek-v4.1-flash".into()],
            ..Default::default()
        };
        let status = inspect(&p).await;
        assert_eq!(status["available"], false);
        assert!(status["reason"].as_str().unwrap().contains("不可用：workbuddy 桥接未启动"));
    }
    #[test]
    fn e_agy_availability_is_not_usage_and_timeout_is_not_login_failure() {
        assert_eq!(agy_login_reason(true, true, false), None);
        assert!(agy_login_reason(true, false, false).unwrap().contains("凭证不存在"));
        let timeout = agy_login_reason(false, true, true).unwrap();
        assert!(timeout.contains("超时"));
        assert!(!timeout.contains("登录"));
    }
    #[test]
    fn e_sdk_discovery_uses_resolved_fable_id_without_inventing_52() {
        let raw = json!([{"value":"claude-fable-5-1[1m]","resolvedModel":"claude-fable-5-1"},{"value":"haiku","resolvedModel":"claude-haiku-5-5"}]);
        let ids = discovered_claude_models(&raw);
        assert_eq!(ids, vec!["claude-fable-5-1", "claude-haiku-5-5"]);
        assert_eq!(crate::claude_bridge::normalize_claude_model(&ids[0]), ids[0]);
    }
    #[test]
    fn e_known_model_merge_deduplicates_and_marks_only_missing_supplements() {
        let (ids, marked) = merge_claude_models(vec!["claude-fable-5-1".into()]);
        assert_eq!(ids, vec!["claude-fable-5-1", "claude-fable-5-2"]);
        assert_eq!(marked, vec!["claude-fable-5-2"]);
        let (ids, marked) = merge_claude_models(vec!["claude-fable-5-2".into(), "claude-fable-5-2".into()]);
        assert_eq!(ids, vec!["claude-fable-5-2"]);
        assert!(marked.is_empty());
    }
    #[cfg(windows)]
    #[test]
    fn e_reimported_user_key_wins_over_inherited_process_key() {
        let name = format!("HARNESS_E_KEY_RELOAD_TEST_{}", std::process::id());
        struct Reset(String);
        impl Drop for Reset {
            fn drop(&mut self) {
                let _ = harness_process::command("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &format!("[Environment]::SetEnvironmentVariable('{}',$null,'User')", self.0),
                    ])
                    .output();
                std::env::remove_var(&self.0);
            }
        }
        let _reset = Reset(name.clone());
        std::env::set_var(&name, "inherited-old-test-key");
        for value in ["imported-first-test-key", "imported-second-test-key"] {
            let output = harness_process::command("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!("[Environment]::SetEnvironmentVariable('{name}','{value}','User')"),
                ])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(user_key(&name).as_deref(), Some(value));
        }
    }
    #[test]
    fn discovery_paths_and_agy_single_source() {
        let mut p = ProviderConfig {
            id: "x".into(),
            kind: "responses".into(),
            base_url: "https://example.test/provider/v1/".into(),
            api_key_env: "X".into(),
            models: vec![],
            ..Default::default()
        };
        assert_eq!(models_url(&p), "https://example.test/provider/v1/models");
        p.kind = "deepseek".into();
        p.base_url = "https://api.deepseek.com".into();
        assert_eq!(models_url(&p), "https://api.deepseek.com/models");
        assert_eq!(agy_model("gemini-4-hydrogen-medium", harness_types::ThinkingLevel::High), "gemini-4-hydrogen-high");
    }
    #[test]
    fn agy_models_parse_filters_gemini4_and_merges_without_duplicates() {
        let fake_stdout = "gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-low\tGemini 4 Neon (Low)
gemini-4-carbon-medium\tGemini 4 Carbon (Medium)
gemini-4-carbon-high\tGemini 4 Carbon (High)
gemini-4-carbon-low\tGemini 4 Carbon (Low)
gemini-4-argon-medium\tGemini 4 Argon (Medium)
gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)
gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
gemini-pro-orchestrator\tOrchestrator (Carbon)
gemini-helium-high\tGemini Helium (High)
gemini-helium-low\tGemini Helium (Low)
gemini-3.8-flash-high\tGemini 3.8 Flash (High)
claude-opus-5-5-low\tClaude Opus 5.5 (Low)
gpt-oss-120b-medium\tGPT-OSS 120B (Medium)
";
        let parsed = parse_agy_models_output(fake_stdout);
        assert!(parsed.iter().all(|id| !id.starts_with("gemini-4-argon-")));
        assert_eq!(
            parsed,
            vec![
                "gemini-4-neon-high",
                "gemini-4-neon-xhigh",
                "gemini-4-neon-medium",
                "gemini-4-neon-low",
                "gemini-4-carbon-medium",
                "gemini-4-carbon-high",
                "gemini-4-carbon-low",
                "gemini-4-hydrogen-low",
                "gemini-helium-high",
                "gemini-helium-low",
            ]
        );
        let existing = vec!["gemini-4-hydrogen-low".to_owned(), "gemini-4-argon-low".to_owned()];
        let merged = merge_agy_models(&existing, &parsed);
        assert!(merged.iter().all(|id| !id.starts_with("gemini-4-argon-")));
        assert_eq!(
            merged,
            vec![
                "gemini-4-hydrogen-low",
                "gemini-4-neon-high",
                "gemini-4-neon-xhigh",
                "gemini-4-neon-medium",
                "gemini-4-neon-low",
                "gemini-4-carbon-medium",
                "gemini-4-carbon-high",
                "gemini-4-carbon-low",
                "gemini-helium-high",
                "gemini-helium-low",
            ]
        );
    }
    #[test]
    fn agy_models_command_failure_returns_chinese_error() {
        let spawn_err = parse_agy_models_command_result(Ok(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "agy not found",
        ))));
        let err_msg = spawn_err.unwrap_err();
        assert!(err_msg.contains("不可用"), "expected Chinese error, got: {err_msg}");

        let empty_err = parse_agy_models_command_result(Ok(Ok(std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: b"claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n".to_vec(),
            stderr: Vec::new(),
        })));
        assert!(empty_err.unwrap_err().contains("未发现 gemini-4"));
    }

    #[tokio::test]
    async fn head_5xx_is_not_marked_available_when_discover_models_is_off() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });
        let cfg = ProviderConfig {
            id: "custom-ds".into(),
            kind: "deepseek".into(),
            base_url: format!("http://{addr}"),
            discover_models: false,
            ..Default::default()
        };
        let res = inspect_with_key(
            &cfg,
            &harness_types::SystemClock,
            false,
            crate::ClaudeChannel::default(),
            Some("k".into()),
        )
        .await;
        let _ = srv.await;
        assert_eq!(res["available"], false);
        assert_eq!(res["connectivity"], "reachable");
    }
}
