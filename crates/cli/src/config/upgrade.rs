//! Brings the config file of an older release up to date.

use super::AppConfig;
use serde_json::{json, Value};

const TIERS: [&str; 4] = ["low", "med", "high", "xhigh"];

/// Applies the steps that `config` has not seen yet and returns the version it had,
/// or nothing when it is current. A step gives the same result for ever: it must not
/// follow later changes of the names it writes.
pub(super) fn to_current(config: &mut Value) -> serde_json::Result<Option<u64>> {
    let version = config["schema_version"].as_u64().unwrap_or(0);
    if version >= AppConfig::CURRENT_SCHEMA_VERSION {
        return Ok(None);
    }
    if version < 17 {
        add_missing_defaults(config)?;
    }
    if version < 19 {
        name_claude_models_in_full(config);
    }
    if version < 20 && config["decision_api"].is_null() {
        config["decision_api"] = serde_json::to_value(harness_providers::decision::DecisionConfig::default())?;
    }
    config["schema_version"] = json!(AppConfig::CURRENT_SCHEMA_VERSION);
    Ok(Some(version))
}

/// Providers and tiers of the user stay as they are, with their address, key and models.
fn add_missing_defaults(config: &mut Value) -> serde_json::Result<()> {
    let defaults = serde_json::to_value(AppConfig::default())?;
    let mut providers = config["providers"].as_array().cloned().unwrap_or_default();
    for preset in defaults["providers"].as_array().into_iter().flatten() {
        if !providers.iter().any(|provider| provider["id"] == preset["id"]) {
            providers.push(preset.clone());
        }
    }
    config["providers"] = json!(providers);
    for tier in TIERS {
        if config["tiers"][tier].is_null() {
            config["tiers"][tier] = defaults["tiers"][tier].clone();
        }
    }
    Ok(())
}

fn name_claude_models_in_full(config: &mut Value) {
    let full_name = |name: &str| match name.strip_prefix("claude/").unwrap_or(name) {
        "haiku" => Some("claude-haiku-5-5"),
        "opus" => Some("claude-opus-5-5"),
        "sonnet" => Some("claude-sonnet-5-5"),
        "fable" => Some("claude-fable-5-2"),
        _ => None,
    };
    for provider in config["providers"].as_array_mut().into_iter().flatten() {
        if provider["kind"].as_str().is_some_and(|kind| kind.starts_with("claude")) {
            for model in provider["models"].as_array_mut().into_iter().flatten() {
                if let Some(name) = model.as_str().and_then(full_name) {
                    *model = json!(name);
                }
            }
        }
    }
    for tier in TIERS {
        for kind in ["primary", "fallback"] {
            let target = &mut config["tiers"][tier][kind];
            if target["provider_id"] == "claude-bridge" {
                if let Some(name) = target["model_id"].as_str().and_then(full_name) {
                    target["model_id"] = json!(name);
                }
            }
        }
    }
}
