//! The models of the installed AGY, and why it cannot be used.

use std::time::Duration;

use super::cli_probe::{probe_cli, timed_out, CliProbeOutput};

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

pub(super) fn agy_credentials_exist() -> bool {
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

/// AGY chat models: `gemini-4-<family>-<effort>` or the newer `gemini-<family>-<effort>` (`gemini-helium-high`).
/// Not Argon, not the orchestrators (`gemini-pro-orchestrator*`) and no other versions (`gemini-3.8-flash-*`).
pub fn is_agy_family_model(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("gemini-") else { return false };
    let rest = rest.strip_prefix("4-").unwrap_or(rest);
    let Some((family, effort)) = rest.split_once('-') else { return false };
    !family.is_empty()
        && family != "argon"
        && family.chars().all(|c| c.is_ascii_lowercase())
        && matches!(effort, "low" | "medium" | "high" | "xhigh")
}

/// The AGY chat models in the output of `agy models` (see [`is_agy_family_model`]), in its order and without
/// duplicates.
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

/// Adds newly found AGY models to the configured list. Nothing is removed or moved.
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

/// Asks `agy models` for the chat models. Only for a manual refresh.
pub async fn discover_agy_models() -> Result<Vec<String>, String> {
    let mut command = harness_process::command(crate::agy_bridge::resolve_agy_bin(None));
    command.arg("models");
    agy_models_from(probe_cli(command, Duration::from_secs(20)).await)
}

/// The models that `agy models` printed, or why there are none in words for the user.
pub(super) fn agy_models_from(answer: Result<CliProbeOutput, String>) -> Result<Vec<String>, String> {
    match answer {
        Err(reason) if timed_out(&reason) => {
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

/// Expand AGY wire model ID via unified CapabilityTable.
pub fn agy_model(model: &str, thinking: harness_types::ThinkingLevel) -> String {
    crate::capabilities::CapabilityTable::shared().expand_model("agy", "agy", model, thinking)
}
