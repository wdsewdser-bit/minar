//! Which models a provider offers, asked from its API.

use std::time::Duration;

use harness_types::text::clip_chars;
use serde_json::{json, Value};

use super::agy_models::{agy_credentials_exist, agy_login_reason, discover_agy_models, merge_agy_models};
use super::claude_models::{claude_models, claude_models_command, merge_claude_models};
use super::cli_probe::{cli, probe_cli, timed_out, CliProbeOutput};
use super::config::ProviderConfig;
use crate::CLAUDE_FALLBACK;

/// Where a provider lists its models.
pub fn models_url(p: &ProviderConfig) -> String {
    if p.kind == "deepseek" {
        let base = p.base_url.trim_end_matches('/');
        return format!("{}/models", base.strip_suffix("/chat/completions").unwrap_or(base));
    }
    crate::resolve_v1_endpoint(&p.base_url, "models")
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

/// What the settings page shows of a provider: its models, whether it answers, and what is wrong if it does not.
///
/// `key` is the API key of a provider that has one. `discover_agy` also asks the AGY program for its models.
pub async fn inspect_with_key(
    p: &ProviderConfig,
    clock: &dyn harness_types::Clock,
    discover_agy: bool,
    channel: crate::ClaudeChannel,
    key: Option<String>,
) -> Value {
    let mut result = not_asked(p, clock.now_ms());
    if p.kind == "agy" {
        inspect_agy(p, discover_agy, &mut result).await;
    } else if !p.kind.starts_with("claude") {
        inspect_api(p, key, &mut result).await;
    } else if channel == crate::ClaudeChannel::InteractiveCli {
        inspect_interactive_claude(channel, &mut result).await;
    } else {
        inspect_claude(channel, &mut result).await;
    }
    result
}

/// The answer while nothing was asked: the saved models, not available.
fn not_asked(p: &ProviderConfig, now_ms: i64) -> Value {
    let mut result = json!({
        "provider_id": p.id,
        "kind": p.kind,
        "base_url": p.base_url,
        "api_key_env": p.api_key_env,
        "models": p.with_custom_models(&p.models),
        "available": false,
        "connectivity": "unchecked",
        "conversation_status": "unavailable",
        "checked_at_ms": now_ms,
        "models_source": "fallback",
        "models_error": null,
        "account": null,
        "key_set": false,
    });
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
    result
}

async fn inspect_agy(p: &ProviderConfig, discover: bool, result: &mut Value) {
    let version = agy_version().await;
    let no_answer = version.as_ref().is_err_and(|reason| timed_out(reason));
    let version_ok = version.is_ok_and(|o| o.status.success());
    if let Some(reason) = agy_login_reason(version_ok, agy_credentials_exist(), no_answer) {
        result["reason"] = json!(reason);
        // A timed-out probe is inconclusive, not a confirmed outage.
        if no_answer {
            result["transient"] = json!(true);
        }
        if discover {
            result["models_error"] = json!(reason);
        }
        return;
    }
    result["available"] = json!(true);
    result["connectivity"] = json!("reachable");
    result["conversation_status"] = json!("ready");
    result["key_set"] = json!(true);
    result["reason"] = json!("AGY is installed and has credentials");
    result["models_source"] = json!("builtin");
    if discover {
        show_agy_models(&p.models, discover_agy_models().await, result);
    }
}

async fn agy_version() -> Result<CliProbeOutput, String> {
    let command = || {
        let mut command = harness_process::command(crate::agy_bridge::resolve_agy_bin(None));
        command.arg("--version");
        command
    };
    let version = probe_cli(command(), Duration::from_secs(5)).await;
    if version.as_ref().is_err_and(|reason| timed_out(reason)) {
        // Startup/hot-switch load can stall a cold CLI start; retry once with a longer budget.
        return probe_cli(command(), Duration::from_secs(20)).await;
    }
    version
}

/// A list that cannot be read keeps the saved models.
pub(super) fn show_agy_models(saved: &[String], discovered: Result<Vec<String>, String>, result: &mut Value) {
    match discovered {
        Ok(discovered) => {
            let merged = merge_agy_models(saved, &discovered);
            result["reason"] = json!(format!("AGY is installed and has credentials; models read: {}", merged.len()));
            result["models"] = json!(merged);
            result["models_source"] = json!("discovered");
            result["models_error"] = Value::Null;
        }
        Err(err) => {
            result["models_error"] = json!(err);
            result["reason"] = json!(format!("The AGY models could not be read again: {err}"));
        }
    }
}

async fn inspect_interactive_claude(channel: crate::ClaudeChannel, result: &mut Value) {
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
    result["models_error"] =
        json!("The interactive CLI cannot list its models; this is a fixed list, the SDK was not called");
    result["available"] = json!(available);
    result["key_set"] = json!(available);
    result["connectivity"] = json!(if available { "reachable" } else { "unchecked" });
    result["conversation_status"] = json!(if available { "ready" } else { "unavailable" });
    result["reason"] = json!(status["reason"].as_str().unwrap_or(if available {
        "The separate CLI profile is logged in (experimental)"
    } else {
        "The self-check of the interactive CLI failed or timed out"
    }));
}

async fn inspect_claude(channel: crate::ClaudeChannel, result: &mut Value) {
    let status: Value = match cli("claude", &["auth", "status"], channel, Duration::from_secs(12)).await {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or(Value::Null),
        Err(reason) => {
            result["reason"] = json!(reason);
            return;
        }
    };
    if status["loggedIn"] != true {
        result["reason"] = json!("Claude is not logged in; run claude auth login");
        return;
    }
    result["account"] = status.get("email").cloned().unwrap_or(json!("Signed in with a Claude subscription"));
    show_claude_models(claude_models(channel).await, result);
    result["available"] = json!(true);
    result["connectivity"] = json!("reachable");
    result["conversation_status"] = json!("ready");
    result["key_set"] = json!(true);
    result["reason"] = json!("Signed in");
}

/// Models that are known to work are added to the list of the SDK, and to the built-in one if the SDK has none.
pub(super) fn show_claude_models(discovered: Result<(Vec<String>, Value), String>, result: &mut Value) {
    let models = match discovered {
        Ok((models, capabilities)) => {
            result["thinking_capabilities"] = capabilities;
            result["models_source"] = json!("sdk");
            models
        }
        Err(reason) => {
            result["models_source"] = json!("fallback");
            result["models_error"] = json!(format!("Fallback list: {reason}"));
            CLAUDE_FALLBACK.iter().map(|model| model.to_string()).collect()
        }
    };
    let (models, supplemental) = merge_claude_models(models);
    result["models"] = json!(models);
    result["models_supplemental"] = json!(supplemental);
}

async fn inspect_api(p: &ProviderConfig, key: Option<String>, result: &mut Value) {
    result["key_source"] = json!(if p.api_key_env.is_empty() { "direct" } else { "env" });
    let Some(key) = key else {
        result["reason"] = if p.api_key_env.is_empty() {
            json!("The key stored on this computer is missing or cannot be read; enter it again")
        } else {
            json!(format!("The key is missing: import it, or set {}", p.api_key_env))
        };
        return;
    };
    result["key_set"] = json!(true);
    let Ok(client) =
        reqwest::Client::builder().timeout(Duration::from_secs(12)).redirect(reqwest::redirect::Policy::none()).build()
    else {
        return;
    };
    if !p.discover_models {
        return inspect_connection(&client, &p.base_url, result).await;
    }
    let mut list = ModelList { client, provider: p, key: &key, url: models_url(p), at_site_root: false };
    let response = match list.first_page().await {
        Ok(response) => response,
        Err(e) => {
            result["connectivity"] = json!("unreachable");
            result["reason"] = json!(if p.id == "workbuddy" {
                "Not available: the workbuddy bridge is not running"
            } else if e.is_timeout() {
                "The connection timed out; start the local bridge or check the network"
            } else {
                "The connection failed; start the local bridge or check the address"
            });
            result["models_error"] = json!("The models could not be read");
            return;
        }
    };
    result["connectivity"] = json!("reachable");
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status.is_success() {
        let (models, incomplete) = list.all_pages(serde_json::from_str(&body).unwrap_or(Value::Null)).await;
        if let Some(reason) = incomplete {
            result["models_error"] = json!(reason);
        }
        show_api_models(p, &key, models, result);
    } else if p.kind == "anthropic" && status == 404 {
        result["available"] = json!(true);
        result["conversation_status"] = json!("unverified");
        result["models_error"] = json!(
            "The model list was not found (404); the compatible address at the root of the same site was tried too"
        );
        result["reason"] = json!("The model list was not found, so no model can be chosen automatically; the first real request shows whether you may chat");
    } else {
        let summary = clip_chars(body.replace(&key, "[REDACTED]").trim(), 400, "...");
        result["reason"] = json!(format!(
            "The connection check failed ({}); check the address, the key or the provider",
            status.as_u16()
        ));
        result["models_error"] = json!(summary);
    }
}

/// Connectivity only: an unauthenticated HEAD to the base URL (no key sent, no /models request).
async fn inspect_connection(client: &reqwest::Client, base_url: &str, result: &mut Value) {
    result["discover_models"] = json!(false);
    result["models_source"] = json!("config");
    match client.head(base_url).send().await {
        Ok(resp) if resp.status().is_server_error() => {
            result["connectivity"] = json!("reachable");
            result["available"] = json!(false);
            result["reason"] = json!(format!(
                "The provider has an error (HTTP {}); check the address or the state of the provider",
                resp.status().as_u16()
            ));
        }
        Ok(_) => {
            result["connectivity"] = json!("reachable");
            result["available"] = json!(true);
            result["conversation_status"] = json!("unverified");
            result["reason"] = json!(
                "Reachable (models are not listed automatically); the first real conversation shows whether you may chat"
            );
        }
        Err(_) => {
            result["connectivity"] = json!("unreachable");
            result["reason"] = json!("The connection check failed; check the address or the network");
        }
    }
}

/// The list of models an API offers.
struct ModelList<'a> {
    client: reqwest::Client,
    provider: &'a ProviderConfig,
    key: &'a str,
    url: String,
    /// The list was not beside the endpoint, so it is asked for at the root of the site.
    at_site_root: bool,
}

impl ModelList<'_> {
    fn request(&self) -> reqwest::RequestBuilder {
        let mut request = self.client.get(&self.url);
        if self.provider.kind == "anthropic" {
            request = request.header("x-api-key", self.key).header("anthropic-version", "2023-06-01");
        }
        if self.at_site_root || self.provider.kind != "anthropic" {
            request = request.bearer_auth(self.key);
        }
        request
    }

    async fn first_page(&mut self) -> reqwest::Result<reqwest::Response> {
        let mut response = self.request().send().await;
        if self.provider.kind == "anthropic" && response.as_ref().is_ok_and(|r| r.status() == 404) {
            for url in anthropic_fallbacks(self.provider) {
                self.url = url;
                self.at_site_root = true;
                response = self.request().send().await;
                if response.as_ref().is_ok_and(|r| r.status().is_success()) {
                    break;
                }
            }
        }
        response
    }

    /// The models of all pages, and why some are missing if they are.
    async fn all_pages(&self, mut page: Value) -> (Vec<Value>, Option<&'static str>) {
        let mut models = page["data"].as_array().cloned().unwrap_or_default();
        let mut cursors = std::collections::HashSet::new();
        while self.provider.kind == "anthropic" && page["has_more"] == true {
            let Some(cursor) = page["last_id"].as_str().filter(|id| !id.is_empty()) else {
                return (
                    models,
                    Some("The Anthropic model catalogue is incomplete: the cursor of the next page is missing"),
                );
            };
            if cursors.len() >= 9 || !cursors.insert(cursor.to_owned()) {
                return (
                    models,
                    Some("The Anthropic model catalogue is incomplete: too many pages, or a repeated cursor"),
                );
            }
            page = match self.page_after(cursor).await {
                Ok(next) if next["data"].is_array() => next,
                _ => {
                    return (
                        models,
                        Some("The Anthropic model catalogue is incomplete: the next page could not be loaded"),
                    );
                }
            };
            models.extend(page["data"].as_array().into_iter().flatten().cloned());
        }
        (models, None)
    }

    async fn page_after(&self, cursor: &str) -> reqwest::Result<Value> {
        self.request().query(&[("after_id", cursor)]).send().await?.error_for_status()?.json().await
    }
}

/// A model that repeats the key in its name is left out: nothing of the key may be shown.
fn show_api_models(p: &ProviderConfig, key: &str, mut data: Vec<Value>, result: &mut Value) {
    result["available"] = json!(true);
    result["conversation_status"] = json!("unverified");
    result["reason"] = json!("Reachable; whether you may chat is not known until the first real conversation");
    data.retain(|m| {
        m["id"].as_str().is_some_and(|id| !id.trim().is_empty() && !id.contains(key))
            && !["name", "display_name"].iter().any(|field| m[*field].as_str().is_some_and(|v| v.contains(key)))
    });
    let models: Vec<_> = data.iter().filter_map(|m| m["id"].as_str()).map(str::to_owned).collect();
    let capabilities = extract_api_model_capabilities(&Value::Array(data));
    if !capabilities.is_empty() {
        result["model_capabilities"] = json!(capabilities);
    }
    if models.is_empty() {
        result["models_error"] = json!("The model list is empty or has an unknown format");
        result["reason"] = json!("The models could not be read, so none can be chosen automatically; start a conversation with a configured model to see whether you may chat");
    } else {
        result["models"] = json!(p.with_custom_models(&models));
        result["models_source"] = json!("api");
    }
}

/// Extract optional dynamic capabilities from /v1/models.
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
