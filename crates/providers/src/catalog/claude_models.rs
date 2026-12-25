//! The models of the installed Claude Code.

use std::time::Duration;

use serde_json::{json, Value};

use super::cli_probe::probe_cli;
use crate::CLAUDE_KNOWN_AVAILABLE;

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
pub(super) fn claude_models_command(channel: crate::ClaudeChannel) -> Result<std::process::Command, String> {
    let script = harness_process::resource("bridge/claude/models.mjs")
        .ok_or("bridge/claude/models.mjs is missing from the installation")?;
    let mut command = harness_process::command(harness_process::node_bin());
    command.arg(script).env("HARNESS_CLAUDE_CHANNEL", channel.as_str());
    Ok(command)
}

pub(super) async fn claude_models(channel: crate::ClaudeChannel) -> Result<(Vec<String>, Value), String> {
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
        return Err("The SDK could not list its models".into());
    }
    let raw: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| "The model list of the SDK has a wrong format")?;
    let models = discovered_claude_models(&raw);
    let mut capabilities = serde_json::Map::new();
    for entry in raw.as_array().into_iter().flatten() {
        if let Some(id) = entry["resolvedModel"].as_str() {
            capabilities.insert(id.trim_end_matches("[1m]").to_owned(),json!({"supports_effort":entry["supportsEffort"],"effort_levels":entry["supportedEffortLevels"],"adaptive":entry["supportsAdaptiveThinking"]}));
        }
    }
    if models.is_empty() {
        Err("The model list of the SDK is empty".into())
    } else {
        Ok((models, Value::Object(capabilities)))
    }
}
