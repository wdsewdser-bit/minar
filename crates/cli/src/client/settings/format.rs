//! The settings as lines of text.

use super::{Answer, SettingsSection, SettingsSnapshot, INDIVIDUAL_SECTIONS};
use serde_json::{Map, Value};

impl SettingsSnapshot {
    pub(in crate::client) fn to_text(&self, section: SettingsSection) -> String {
        let mut out = vec![format!("=== {} ({}) ===", section.label(), section.key())];
        match section {
            SettingsSection::All => {
                return INDIVIDUAL_SECTIONS.iter().map(|&one| self.to_text(one)).collect::<Vec<_>>().join("\n");
            }
            SettingsSection::Features => format_features(&self.features, &mut out),
            SettingsSection::Tiers => {
                format_tiers(&self.tiers, &mut out);
                format_models(&self.models, &mut out);
            }
            SettingsSection::Decision => format_decision(&self.decision, &mut out),
            SettingsSection::Providers => {
                format_providers(&self.providers, &mut out);
                self.format_channels(&mut out);
            }
            SettingsSection::Mcp => format_mcp(&self.mcp, &mut out),
            SettingsSection::Devices => format_devices(&self.devices, &mut out),
            SettingsSection::Usage => format_usage(&self.usage, &mut out),
            SettingsSection::Appearance => {
                out.push("  Appearance preferences (theme, language, notifications, message timestamps)".into());
                out.push("  are stored locally in the Web browser and are not managed on the server.".into());
            }
        }
        out.push(String::new());
        out.join("\n")
    }

    fn format_channels(&self, out: &mut Vec<String>) {
        if let Some(v) = part(&self.chatgpt, "chatgpt", out) {
            let state = v["login_state"].as_str().unwrap_or("unknown");
            let account = v["account_id"].as_str().or_else(|| v["email"].as_str()).unwrap_or("-");
            out.push(format!("  chatgpt: state={state}, account={account}"));
        }
        if let Some(v) = part(&self.claude_channel, "claude.channel", out) {
            out.push(format!("  claude_channel: {}", compact_value(&v["channel"])));
        }
        if let Some(v) = part(&self.cache_keepalive, "cache.keepalive", out) {
            let enabled = v["config"]["enabled"].as_bool().unwrap_or(false);
            let mode = v["config"]["mode"].as_str().unwrap_or("-");
            out.push(format!("  cache_keepalive: enabled={enabled}, mode={mode}"));
        }
    }
}

/// The answer of a section with one answer. Without one it writes why.
fn loaded<'a>(answer: &'a Answer, out: &mut Vec<String>) -> Option<&'a Value> {
    match answer {
        Some(Ok(value)) => return Some(value),
        Some(Err(error)) => out.push(format!("  error: {error}")),
        None => out.push("  (not loaded)".into()),
    }
    None
}

/// The answer of one part of a section. An error is written with the name of the part.
fn part<'a>(answer: &'a Answer, name: &str, out: &mut Vec<String>) -> Option<&'a Value> {
    match answer.as_ref()? {
        Ok(value) => Some(value),
        Err(error) => {
            out.push(format!("  {name} error: {error}"));
            None
        }
    }
}

fn items<'a>(list: &'a Value) -> impl Iterator<Item = &'a Value> {
    list.as_array().into_iter().flatten()
}

fn format_features(answer: &Answer, out: &mut Vec<String>) {
    let Some(v) = loaded(answer, out) else { return };
    out.push(format!("  active_preset: {}", v["active_preset"].as_str().unwrap_or("custom")));
    if let Some(window) = v["global_context_window"].as_u64() {
        out.push(format!("  global_context_window: {window}"));
    }
    if let Some(flags) = v["features"].as_object() {
        for (name, state) in [("enabled", true), ("disabled", false)] {
            let flags: Vec<&str> = flags
                .iter()
                .filter(|(_, value)| value.as_bool() == Some(state))
                .map(|(flag, _)| flag.as_str())
                .collect();
            let list = if flags.is_empty() { "-".into() } else { flags.join(", ") };
            out.push(format!("  {name} ({}): {list}", flags.len()));
        }
    }
    if let Some(overrides) = v["model_overrides"].as_object().filter(|overrides| !overrides.is_empty()) {
        out.push(format!("  model_overrides: {}", overrides.len()));
    }
}

fn format_tiers(answer: &Answer, out: &mut Vec<String>) {
    if answer.is_none() {
        out.push("  tiers: (not loaded)".into());
    }
    let Some(v) = part(answer, "tiers", out) else { return };
    for t in items(&v["tiers"]) {
        let tier = t["tier"].as_str().unwrap_or("?");
        let provider = t["primary"]["provider_id"].as_str().unwrap_or("-");
        let model = t["primary"]["model_id"].as_str().unwrap_or("-");
        let status = match t["primary"]["selection_status"].as_str() {
            None | Some("") => String::new(),
            Some(status) => format!(" [{status}]"),
        };
        let fallback = match (t["fallback"]["provider_id"].as_str(), t["fallback"]["model_id"].as_str()) {
            (Some(provider), Some(model)) => format!(" | fallback: {provider}/{model}"),
            _ => String::new(),
        };
        out.push(format!("  {tier}: {provider}/{model}{status}{fallback}"));
    }
}

fn format_models(answer: &Answer, out: &mut Vec<String>) {
    const SHOWN: usize = 12;
    let Some(models) = part(answer, "models", out).and_then(|v| v["items"].as_array()) else { return };
    let enabled = |model: &Value| model["enabled"].as_bool() == Some(true);
    out.push(format!("  models: {} total ({} enabled)", models.len(), models.iter().filter(|m| enabled(m)).count()));
    for model in models.iter().take(SHOWN) {
        let provider_id = model["provider_id"].as_str().unwrap_or("?");
        let model_id = model["model_id"].as_str().unwrap_or("?");
        out.push(format!("    - {provider_id}/{model_id} [{}]", if enabled(model) { "on" } else { "off" }));
    }
    if models.len() > SHOWN {
        out.push(format!("    ... and {} more", models.len() - SHOWN));
    }
}

fn format_decision(answer: &Answer, out: &mut Vec<String>) {
    let Some(v) = loaded(answer, out) else { return };
    let on = |key: &str| v[key].as_bool().unwrap_or(false);
    let text = |key: &str| v[key].as_str().unwrap_or("-");
    let count = |key: &str| v[key].as_array().map_or(0, Vec::len);
    out.push(format!(
        "  configured: {} | backend: {} | mode: {}",
        on("configured"),
        text("prefetch_backend"),
        text("prefetch_mode"),
    ));
    out.push(format!(
        "  auto_tier: {} (mode: {}, shadow: {}) | early_stop: {}",
        on("auto_tier"),
        text("auto_tier_mode"),
        on("auto_tier_shadow"),
        on("early_stop"),
    ));
    out.push(format!(
        "  api_key_env: {} | saved_keys: {} | env_keys: {}",
        text("api_key_env"),
        count("saved_keys"),
        count("environment_keys"),
    ));
    for key in items(&v["keys"]) {
        out.push(format!(
            "    key #{}: ...{} ({})",
            key["index"],
            key["suffix"].as_str().unwrap_or("????"),
            key["status"].as_str().unwrap_or("-")
        ));
    }
    if let Some(reason) = v["reason"].as_str() {
        out.push(format!("  status: {reason}"));
    }
}

fn format_providers(answer: &Answer, out: &mut Vec<String>) {
    let Some(providers) = part(answer, "providers", out).and_then(|v| v["items"].as_array()) else { return };
    out.push(format!("  providers ({}):", providers.len()));
    for provider in providers {
        let id = provider["provider_id"].as_str().unwrap_or("?");
        let kind = provider["kind"].as_str().unwrap_or("?");
        let state = if provider["available"].as_bool().unwrap_or(false) { "available" } else { "unavailable" };
        let url = match provider["base_url"].as_str().or_else(|| provider["endpoint"].as_str()) {
            None | Some("") => String::new(),
            Some(url) => format!(" ({url})"),
        };
        out.push(format!("    - {id} [{kind}] {state}{url}"));
    }
}

fn format_mcp(answer: &Answer, out: &mut Vec<String>) {
    let Some(v) = loaded(answer, out) else { return };
    let servers = v["config"]["servers"].as_object();
    out.push(format!("  configured servers: {}", servers.map_or(0, Map::len)));
    // What a server gets, one line for each kind that it has.
    let line = |out: &mut Vec<String>, name: &str, parts: Vec<String>, separator: &str| {
        if !parts.is_empty() {
            out.push(format!("      {name}: {}", parts.join(separator)));
        }
    };
    let pairs = |map: &Value, between: &str| -> Vec<String> {
        let entries = map.as_object().into_iter().flatten();
        entries.map(|(key, value)| format!("{key}{between}{}", value.as_str().unwrap_or("***"))).collect()
    };
    for (name, server) in servers.into_iter().flatten() {
        let state = if server["enabled"].as_bool().unwrap_or(false) { "enabled" } else { "disabled" };
        let url = server["url"].as_str().unwrap_or("");
        let target = if url.is_empty() { server["command"].as_str().unwrap_or("") } else { url };
        out.push(format!("    - {name} [{state}] {target}"));
        line(out, "args", items(&server["args"]).filter_map(Value::as_str).map(str::to_owned).collect(), " ");
        line(out, "env", pairs(&server["env"], "="), ", ");
        line(out, "headers", pairs(&server["headers"], ": "), ", ");
    }
    if let Some(running) = v["runtime"]["servers"].as_array() {
        let tools = v["runtime"]["tools"].as_array().map_or(0, Vec::len);
        out.push(format!("  runtime: {} server(s), {tools} tool(s)", running.len()));
    }
}

fn format_devices(answer: &Answer, out: &mut Vec<String>) {
    let Some(devices) = loaded(answer, out).and_then(|v| v["items"].as_array()) else { return };
    out.push(format!("  devices ({}):", devices.len()));
    for device in devices {
        let id = device["id"].as_str().unwrap_or("?");
        let label = device["label"].as_str().unwrap_or("-");
        let scopes = match device["scopes"].as_array() {
            Some(scopes) => scopes.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
            None => "-".into(),
        };
        let last_seen = device["last_seen_ms"].as_i64().map_or_else(|| "never".into(), format_timestamp_ms);
        let revoked = if device["revoked_at_ms"].is_i64() { " [REVOKED]" } else { "" };
        out.push(format!("    - {id} ({label}) scopes=[{scopes}] last_seen={last_seen}{revoked}"));
    }
}

fn format_usage(answer: &Answer, out: &mut Vec<String>) {
    let Some(v) = loaded(answer, out) else { return };
    let Some(fields) = v.as_object() else {
        out.push(format!("  {}", compact_value(v)));
        return;
    };
    for (name, value) in fields {
        let empty = value.is_null() || value.as_object().is_some_and(Map::is_empty);
        if name == "quota_buckets" && !value.is_null() {
            format_quota_buckets(value, out);
        } else if !empty {
            out.push(format!("  {name}: {}", compact_value(value)));
        }
    }
}

/// One readable line per quota window instead of raw JSON.
fn format_quota_buckets(buckets: &Value, out: &mut Vec<String>) {
    out.push("  quota:".into());
    for bucket in items(buckets) {
        let label = bucket["label"].as_str().or(bucket["provider_id"].as_str()).unwrap_or("-");
        let stale = if bucket["stale"] == true { " (stale)" } else { "" };
        out.push(format!("    {label}{stale}"));
        let mut shown = false;
        let named = [("5h", &bucket["five_hour"]), ("weekly", &bucket["weekly"])];
        let extra = bucket["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|w| (w["label"].as_str().or(w["id"].as_str()).unwrap_or("window"), w));
        for (name, window) in named.into_iter().chain(extra) {
            let Some(used) = window["used_percent"].as_f64() else { continue };
            let reset = window["reset_at_ms"]
                .as_i64()
                .map(|ms| format!(", resets {}", format_timestamp_ms(ms)))
                .unwrap_or_default();
            out.push(format!("      {name}: {used:.0}% used{reset}"));
            shown = true;
        }
        if !shown {
            let reason = bucket["unavailable_reason"].as_str().unwrap_or("no data");
            out.push(format!("      {reason}"));
        }
    }
}

fn compact_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        _ => serde_json::to_string(v).unwrap_or_else(|_| "-".into()),
    }
}

/// Milliseconds since 1970 as "YYYY-MM-DD HH:MM:SS UTC".
pub(in crate::client) fn format_timestamp_ms(ms: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(ms) {
        Some(time) if ms > 0 => time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        _ => "-".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_formatting() {
        assert_eq!(format_timestamp_ms(0), "-");
        assert_eq!(format_timestamp_ms(-10), "-");
        assert_eq!(format_timestamp_ms(1_700_000_000_000), "2023-11-14 22:13:20 UTC");
    }
}
