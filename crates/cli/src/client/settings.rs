use super::rpc::Rpc;
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    All,
    Features,
    Tiers,
    Decision,
    Providers,
    Mcp,
    Devices,
    Usage,
    Appearance,
}

pub const SECTION_NAMES: &[&str] = &[
    "features",
    "tiers",
    "decision",
    "providers",
    "mcp",
    "devices",
    "usage",
    "appearance",
];

pub const INDIVIDUAL_SECTIONS: &[SettingsSection] = &[
    SettingsSection::Features,
    SettingsSection::Tiers,
    SettingsSection::Decision,
    SettingsSection::Providers,
    SettingsSection::Mcp,
    SettingsSection::Devices,
    SettingsSection::Usage,
    SettingsSection::Appearance,
];

impl SettingsSection {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "features" => Some(Self::Features),
            "tiers" | "tier" => Some(Self::Tiers),
            "decision" => Some(Self::Decision),
            "providers" | "provider" => Some(Self::Providers),
            "mcp" => Some(Self::Mcp),
            "devices" | "device" => Some(Self::Devices),
            "usage" => Some(Self::Usage),
            "appearance" => Some(Self::Appearance),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Features => "features",
            Self::Tiers => "tiers",
            Self::Decision => "decision",
            Self::Providers => "providers",
            Self::Mcp => "mcp",
            Self::Devices => "devices",
            Self::Usage => "usage",
            Self::Appearance => "appearance",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All Settings",
            Self::Features => "Features & Presets",
            Self::Tiers => "Model Tiers",
            Self::Decision => "Decision API",
            Self::Providers => "Providers & Accounts",
            Self::Mcp => "MCP Servers",
            Self::Devices => "Devices",
            Self::Usage => "Usage & Quota",
            Self::Appearance => "Appearance & Language",
        }
    }
}

#[derive(Clone, Debug)]
pub enum RpcResult {
    Ok(Value),
    Err(String),
}

impl RpcResult {
    fn to_json(&self) -> Value {
        match self {
            Self::Ok(v) => v.clone(),
            Self::Err(e) => json!({ "error": e }),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SettingsSnapshot {
    pub requested: Option<SettingsSection>,
    pub features: Option<RpcResult>,
    pub tiers: Option<RpcResult>,
    pub models: Option<RpcResult>,
    pub decision: Option<RpcResult>,
    pub providers: Option<RpcResult>,
    pub chatgpt: Option<RpcResult>,
    pub claude_channel: Option<RpcResult>,
    pub cache_keepalive: Option<RpcResult>,
    pub mcp: Option<RpcResult>,
    pub devices: Option<RpcResult>,
    pub usage: Option<RpcResult>,
}

async fn call_sanitized(rpc: &Rpc, method: &str, params: Value, is_mcp: bool) -> RpcResult {
    match rpc.call(method, params).await {
        Ok(val) => {
            let clean = if is_mcp {
                sanitize_mcp(&val)
            } else {
                sanitize_value(&val)
            };
            RpcResult::Ok(clean)
        }
        Err(err) => RpcResult::Err(err.message),
    }
}

async fn maybe_call(
    enabled: bool,
    rpc: &Rpc,
    method: &str,
    params: Value,
    is_mcp: bool,
) -> Option<RpcResult> {
    if enabled {
        Some(call_sanitized(rpc, method, params, is_mcp).await)
    } else {
        None
    }
}

pub async fn fetch(rpc: &Rpc, section: SettingsSection) -> SettingsSnapshot {
    let all = section == SettingsSection::All;
    let want_features = all || section == SettingsSection::Features;
    let want_tiers = all || section == SettingsSection::Tiers;
    let want_decision = all || section == SettingsSection::Decision;
    let want_providers = all || section == SettingsSection::Providers;
    let want_mcp = all || section == SettingsSection::Mcp;
    let want_devices = all || section == SettingsSection::Devices;
    let want_usage = all || section == SettingsSection::Usage;

    let (
        features,
        tiers,
        models,
        decision,
        providers,
        chatgpt,
        claude_channel,
        cache_keepalive,
        mcp,
        devices,
        usage,
    ) = tokio::join!(
        maybe_call(want_features, rpc, "features.get", json!({}), false),
        maybe_call(want_tiers, rpc, "tier.list", json!({}), false),
        maybe_call(
            want_tiers,
            rpc,
            "model.list",
            json!({"include_disabled": true}),
            false,
        ),
        maybe_call(want_decision, rpc, "decision.get", json!({}), false),
        maybe_call(want_providers, rpc, "provider.list", json!({}), false),
        maybe_call(want_providers, rpc, "chatgpt.status", json!({}), false),
        maybe_call(want_providers, rpc, "claude.channel.get", json!({}), false),
        maybe_call(want_providers, rpc, "cache.keepalive.get", json!({}), false),
        maybe_call(want_mcp, rpc, "mcp.get", json!({}), true),
        maybe_call(want_devices, rpc, "device.list", json!({}), false),
        maybe_call(want_usage, rpc, "usage.get", json!({}), false),
    );

    SettingsSnapshot {
        requested: Some(section),
        features,
        tiers,
        models,
        decision,
        providers,
        chatgpt,
        claude_channel,
        cache_keepalive,
        mcp,
        devices,
        usage,
    }
}

impl SettingsSnapshot {
    pub fn to_json(&self, section: SettingsSection) -> Value {
        match section {
            SettingsSection::All => {
                let mut root = Map::new();
                for &sec in INDIVIDUAL_SECTIONS {
                    root.insert(sec.key().to_owned(), self.section_json(sec));
                }
                Value::Object(root)
            }
            other => self.section_json(other),
        }
    }

    fn section_json(&self, section: SettingsSection) -> Value {
        match section {
            SettingsSection::All => self.to_json(SettingsSection::All),
            SettingsSection::Features => self.features.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            SettingsSection::Tiers => json!({
                "tiers": self.tiers.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
                "models": self.models.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            }),
            SettingsSection::Decision => self.decision.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            SettingsSection::Providers => json!({
                "providers": self.providers.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
                "chatgpt": self.chatgpt.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
                "claude_channel": self.claude_channel.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
                "cache_keepalive": self.cache_keepalive.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            }),
            SettingsSection::Mcp => self.mcp.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            SettingsSection::Devices => self.devices.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            SettingsSection::Usage => self.usage.as_ref().map(RpcResult::to_json).unwrap_or(Value::Null),
            SettingsSection::Appearance => json!({
                "storage": "browser_local",
                "note": "Appearance preferences (theme, language, notifications, message timestamps) are stored locally in the Web browser."
            }),
        }
    }

    pub fn to_text(&self, section: SettingsSection) -> String {
        if section == SettingsSection::All {
            let mut parts = Vec::new();
            for &sec in INDIVIDUAL_SECTIONS {
                parts.push(self.format_section(sec));
            }
            return parts.join("\n");
        }
        self.format_section(section)
    }

    pub fn format_section(&self, section: SettingsSection) -> String {
        let mut out = Vec::new();
        out.push(format!("=== {} ({}) ===", section.label(), section.key()));
        match section {
            SettingsSection::All => return self.to_text(SettingsSection::All),
            SettingsSection::Features => format_features(&self.features, &mut out),
            SettingsSection::Tiers => format_tiers(&self.tiers, &self.models, &mut out),
            SettingsSection::Decision => format_decision(&self.decision, &mut out),
            SettingsSection::Providers => format_providers(
                &self.providers,
                &self.chatgpt,
                &self.claude_channel,
                &self.cache_keepalive,
                &mut out,
            ),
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
}

fn push_err(prefix: &str, err: &str, out: &mut Vec<String>) {
    out.push(format!("  {prefix}error: {err}"));
}

fn format_features(res: &Option<RpcResult>, out: &mut Vec<String>) {
    let Some(res) = res else {
        out.push("  (not loaded)".into());
        return;
    };
    match res {
        RpcResult::Err(e) => push_err("", e, out),
        RpcResult::Ok(v) => {
            let preset = v["active_preset"].as_str().unwrap_or("custom");
            out.push(format!("  active_preset: {preset}"));
            if let Some(w) = v["global_context_window"].as_u64() {
                out.push(format!("  global_context_window: {w}"));
            }
            if let Some(flags) = v["features"].as_object() {
                let enabled: Vec<&str> = flags
                    .iter()
                    .filter(|(_, val)| val.as_bool() == Some(true))
                    .map(|(k, _)| k.as_str())
                    .collect();
                let disabled: Vec<&str> = flags
                    .iter()
                    .filter(|(_, val)| val.as_bool() == Some(false))
                    .map(|(k, _)| k.as_str())
                    .collect();
                out.push(format!(
                    "  enabled ({}): {}",
                    enabled.len(),
                    if enabled.is_empty() { "-".into() } else { enabled.join(", ") }
                ));
                out.push(format!(
                    "  disabled ({}): {}",
                    disabled.len(),
                    if disabled.is_empty() { "-".into() } else { disabled.join(", ") }
                ));
            }
            if let Some(overrides) = v["model_overrides"].as_object() {
                if !overrides.is_empty() {
                    out.push(format!("  model_overrides: {}", overrides.len()));
                }
            }
        }
    }
}

fn format_tiers(tiers: &Option<RpcResult>, models: &Option<RpcResult>, out: &mut Vec<String>) {
    match tiers {
        Some(RpcResult::Err(e)) => push_err("tiers ", e, out),
        Some(RpcResult::Ok(v)) => {
            if let Some(arr) = v["tiers"].as_array() {
                for t in arr {
                    let tier = t["tier"].as_str().unwrap_or("?");
                    let p_id = t["primary"]["provider_id"].as_str().unwrap_or("-");
                    let p_model = t["primary"]["model_id"].as_str().unwrap_or("-");
                    let p_status = t["primary"]["selection_status"].as_str().unwrap_or("");
                    let f_id = t["fallback"]["provider_id"].as_str();
                    let f_model = t["fallback"]["model_id"].as_str();
                    let fallback = match (f_id, f_model) {
                        (Some(fp), Some(fm)) => format!(" | fallback: {fp}/{fm}"),
                        _ => String::new(),
                    };
                    let status = if p_status.is_empty() {
                        String::new()
                    } else {
                        format!(" [{p_status}]")
                    };
                    out.push(format!("  {tier}: {p_id}/{p_model}{status}{fallback}"));
                }
            }
        }
        None => out.push("  tiers: (not loaded)".into()),
    }
    match models {
        Some(RpcResult::Err(e)) => push_err("models ", e, out),
        Some(RpcResult::Ok(v)) => {
            if let Some(items) = v["items"].as_array() {
                let enabled = items.iter().filter(|m| m["enabled"].as_bool() == Some(true)).count();
                out.push(format!("  models: {} total ({} enabled)", items.len(), enabled));
                for m in items.iter().take(12) {
                    let pid = m["provider_id"].as_str().unwrap_or("?");
                    let mid = m["model_id"].as_str().unwrap_or("?");
                    let en = if m["enabled"].as_bool() == Some(true) { "on" } else { "off" };
                    out.push(format!("    - {pid}/{mid} [{en}]"));
                }
                if items.len() > 12 {
                    out.push(format!("    ... and {} more", items.len() - 12));
                }
            }
        }
        None => {}
    }
}

fn format_decision(res: &Option<RpcResult>, out: &mut Vec<String>) {
    let Some(res) = res else {
        out.push("  (not loaded)".into());
        return;
    };
    match res {
        RpcResult::Err(e) => push_err("", e, out),
        RpcResult::Ok(v) => {
            out.push(format!(
                "  configured: {} | backend: {} | mode: {}",
                v["configured"].as_bool().unwrap_or(false),
                v["prefetch_backend"].as_str().unwrap_or("-"),
                v["prefetch_mode"].as_str().unwrap_or("-"),
            ));
            out.push(format!(
                "  auto_tier: {} (mode: {}, shadow: {}) | early_stop: {}",
                v["auto_tier"].as_bool().unwrap_or(false),
                v["auto_tier_mode"].as_str().unwrap_or("-"),
                v["auto_tier_shadow"].as_bool().unwrap_or(false),
                v["early_stop"].as_bool().unwrap_or(false),
            ));
            out.push(format!(
                "  api_key_env: {} | saved_keys: {} | env_keys: {}",
                v["api_key_env"].as_str().unwrap_or("-"),
                v["saved_keys"].as_array().map_or(0, Vec::len),
                v["environment_keys"].as_array().map_or(0, Vec::len),
            ));
            if let Some(keys) = v["keys"].as_array() {
                for k in keys {
                    out.push(format!(
                        "    key #{}: ...{} ({})",
                        k["index"],
                        k["suffix"].as_str().unwrap_or("????"),
                        k["status"].as_str().unwrap_or("-")
                    ));
                }
            }
            if let Some(reason) = v["reason"].as_str() {
                out.push(format!("  status: {reason}"));
            }
        }
    }
}

fn format_providers(
    providers: &Option<RpcResult>,
    chatgpt: &Option<RpcResult>,
    claude_channel: &Option<RpcResult>,
    cache_keepalive: &Option<RpcResult>,
    out: &mut Vec<String>,
) {
    match providers {
        Some(RpcResult::Err(e)) => push_err("providers ", e, out),
        Some(RpcResult::Ok(v)) => {
            if let Some(items) = v["items"].as_array() {
                out.push(format!("  providers ({}):", items.len()));
                for p in items {
                    let id = p["provider_id"].as_str().unwrap_or("?");
                    let kind = p["kind"].as_str().unwrap_or("?");
                    let avail = p["available"].as_bool().unwrap_or(false);
                    let url = p["base_url"]
                        .as_str()
                        .or_else(|| p["endpoint"].as_str())
                        .unwrap_or("");
                    let url_part = if url.is_empty() {
                        String::new()
                    } else {
                        format!(" ({url})")
                    };
                    out.push(format!(
                        "    - {id} [{kind}] {}{}",
                        if avail { "available" } else { "unavailable" },
                        url_part
                    ));
                }
            }
        }
        None => {}
    }
    match chatgpt {
        Some(RpcResult::Err(e)) => push_err("chatgpt ", e, out),
        Some(RpcResult::Ok(v)) => {
            let state = v["login_state"].as_str().unwrap_or("unknown");
            let account = v["account_id"].as_str().or_else(|| v["email"].as_str()).unwrap_or("-");
            out.push(format!("  chatgpt: state={state}, account={account}"));
        }
        None => {}
    }
    match claude_channel {
        Some(RpcResult::Err(e)) => push_err("claude.channel ", e, out),
        Some(RpcResult::Ok(v)) => {
            let ch = &v["channel"];
            out.push(format!("  claude_channel: {}", compact_value(ch)));
        }
        None => {}
    }
    match cache_keepalive {
        Some(RpcResult::Err(e)) => push_err("cache.keepalive ", e, out),
        Some(RpcResult::Ok(v)) => {
            let cfg = &v["config"];
            let enabled = cfg["enabled"].as_bool().unwrap_or(false);
            let mode = cfg["mode"].as_str().unwrap_or("-");
            out.push(format!("  cache_keepalive: enabled={enabled}, mode={mode}"));
        }
        None => {}
    }
}

fn format_mcp(res: &Option<RpcResult>, out: &mut Vec<String>) {
    let Some(res) = res else {
        out.push("  (not loaded)".into());
        return;
    };
    match res {
        RpcResult::Err(e) => push_err("", e, out),
        RpcResult::Ok(v) => {
            let servers = v["config"]["servers"].as_object();
            let runtime_servers = v["runtime"]["servers"].as_array();
            let count = servers.map_or(0, Map::len);
            out.push(format!("  configured servers: {count}"));
            if let Some(servers) = servers {
                for (name, cfg) in servers {
                    let enabled = cfg["enabled"].as_bool().unwrap_or(false);
                    let cmd = cfg["command"].as_str().unwrap_or("");
                    let url = cfg["url"].as_str().unwrap_or("");
                    let target = if !url.is_empty() { url } else { cmd };
                    out.push(format!(
                        "    - {name} [{}] {target}",
                        if enabled { "enabled" } else { "disabled" }
                    ));
                    if let Some(args) = cfg["args"].as_array() {
                        if !args.is_empty() {
                            let joined: Vec<String> = args
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect();
                            out.push(format!("      args: {}", joined.join(" ")));
                        }
                    }
                    if let Some(env) = cfg["env"].as_object() {
                        if !env.is_empty() {
                            let pairs: Vec<String> = env
                                .iter()
                                .map(|(k, val)| format!("{k}={}", val.as_str().unwrap_or("***")))
                                .collect();
                            out.push(format!("      env: {}", pairs.join(", ")));
                        }
                    }
                    if let Some(headers) = cfg["headers"].as_object() {
                        if !headers.is_empty() {
                            let pairs: Vec<String> = headers
                                .iter()
                                .map(|(k, val)| format!("{k}: {}", val.as_str().unwrap_or("***")))
                                .collect();
                            out.push(format!("      headers: {}", pairs.join(", ")));
                        }
                    }
                }
            }
            if let Some(rt) = runtime_servers {
                let tools_count = v["runtime"]["tools"].as_array().map_or(0, Vec::len);
                out.push(format!(
                    "  runtime: {} server(s), {} tool(s)",
                    rt.len(),
                    tools_count
                ));
            }
        }
    }
}

fn format_devices(res: &Option<RpcResult>, out: &mut Vec<String>) {
    let Some(res) = res else {
        out.push("  (not loaded)".into());
        return;
    };
    match res {
        RpcResult::Err(e) => push_err("", e, out),
        RpcResult::Ok(v) => {
            if let Some(items) = v["items"].as_array() {
                out.push(format!("  devices ({}):", items.len()));
                for d in items {
                    let id = d["id"].as_str().unwrap_or("?");
                    let label = d["label"].as_str().unwrap_or("-");
                    let scopes = d["scopes"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_else(|| "-".into());
                    let last_seen = d["last_seen_ms"]
                        .as_i64()
                        .map(format_timestamp_ms)
                        .unwrap_or_else(|| "never".into());
                    let revoked = d["revoked_at_ms"].as_i64().map(|_| " [REVOKED]").unwrap_or("");
                    out.push(format!(
                        "    - {id} ({label}) scopes=[{scopes}] last_seen={last_seen}{revoked}"
                    ));
                }
            }
        }
    }
}

fn format_usage(res: &Option<RpcResult>, out: &mut Vec<String>) {
    let Some(res) = res else {
        out.push("  (not loaded)".into());
        return;
    };
    match res {
        RpcResult::Err(e) => push_err("", e, out),
        RpcResult::Ok(v) => {
            if let Some(obj) = v.as_object() {
                for (k, val) in obj {
                    if val.is_null() {
                        continue;
                    }
                    if k == "quota_buckets" {
                        format_quota_buckets(val, out);
                    } else if val.as_object().is_some_and(|o| o.is_empty()) {
                        continue;
                    } else {
                        out.push(format!("  {k}: {}", compact_value(val)));
                    }
                }
            } else {
                out.push(format!("  {}", compact_value(v)));
            }
        }
    }
}

/// 额度桶按行显示，不倾倒原始 JSON / One readable line per quota window instead of raw JSON.
fn format_quota_buckets(val: &Value, out: &mut Vec<String>) {
    out.push("  quota:".into());
    for bucket in val.as_array().into_iter().flatten() {
        let label = bucket["label"].as_str().or(bucket["provider_id"].as_str()).unwrap_or("-");
        let stale = if bucket["stale"] == true { " (stale)" } else { "" };
        out.push(format!("    {label}{stale}"));
        let mut shown = false;
        let named = [("5h", &bucket["five_hour"]), ("weekly", &bucket["weekly"])];
        let extra = bucket["windows"].as_array().into_iter().flatten().map(|w| {
            (w["label"].as_str().or(w["id"].as_str()).unwrap_or("window"), w)
        });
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

/// Format epoch milliseconds as readable UTC timestamp: YYYY-MM-DD HH:MM:SS UTC.
pub fn format_timestamp_ms(ms: i64) -> String {
    if ms <= 0 {
        return "-".into();
    }
    let total_secs = ms / 1000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

// Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Strip userinfo and query parameters from URLs.
pub fn redact_url(raw: &str) -> String {
    let Some(scheme_pos) = raw.find("://") else {
        return raw.to_owned();
    };
    let scheme = &raw[..scheme_pos];
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return raw.to_owned();
    }
    let after_scheme = &raw[scheme_pos + 3..];
    // Authority ends at first '/', '?', or '#'
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let stripped_authority = match authority.rfind('@') {
        Some(at_pos) => &authority[at_pos + 1..],
        None => authority,
    };
    let rest = &after_scheme[auth_end..];
    let rest_no_query = match rest.find('?') {
        Some(q_pos) => match rest[q_pos..].find('#') {
            Some(f_rel) => format!("{}{}", &rest[..q_pos], &rest[q_pos + f_rel..]),
            None => rest[..q_pos].to_owned(),
        },
        None => rest.to_owned(),
    };
    format!("{scheme}://{stripped_authority}{rest_no_query}")
}

fn is_secret_flag(flag: &str) -> bool {
    let f = flag.to_ascii_lowercase();
    matches!(
        f.as_str(),
        "--token"
            | "-t"
            | "--api-key"
            | "--apikey"
            | "--secret"
            | "--password"
            | "--passwd"
            | "--auth"
            | "--auth-token"
            | "--access-token"
            | "--bearer"
            | "--key"
            | "--client-secret"
    )
}

fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["token", "secret", "password", "passwd", "api_key", "api-key", "apikey", "authorization", "cookie"]
        .iter()
        .any(|part| n.contains(part))
}

fn looks_like_secret_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == "***" {
        return false;
    }
    // Common secret prefixes
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "aiza",
        "akia",
        "eyj", // JWT
    ] {
        if lower.starts_with(prefix) && trimmed.len() >= 16 {
            return true;
        }
    }
    // High-entropy long random token heuristic: >= 24 chars, no whitespace, no path separators,
    // contains both letters and digits (or hex/base64-like chars).
    if trimmed.len() >= 24
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains(' ')
        && !trimmed.starts_with('@')
    {
        let has_alpha = trimmed.chars().any(|c| c.is_ascii_alphabetic());
        let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
        let all_token_chars = trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '='));
        if has_alpha && has_digit && all_token_chars {
            return true;
        }
    }
    false
}

fn redact_bearer_in_str(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    if let Some(idx) = lower.find("bearer ") {
        let prefix = &s[..idx + 7];
        return Some(format!("{prefix}***"));
    }
    None
}

pub fn redact_mcp_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut mask_next = false;
    for arg in args {
        if mask_next {
            out.push("***".into());
            mask_next = false;
            continue;
        }
        if is_secret_flag(arg) {
            out.push(arg.clone());
            mask_next = true;
            continue;
        }
        if let Some((flag, _val)) = arg.split_once('=') {
            // KEY=value / --x-token=value：按名字判断，短密钥也打码 / Mask by name so short secrets are covered.
            if is_secret_flag(flag) || (!flag.contains("://") && is_secret_name(flag)) {
                out.push(format!("{flag}=***"));
                continue;
            }
        }
        if let Some((name, _)) = arg.split_once(':') {
            // 请求头形式 "Authorization: Basic x" / Header-style arguments.
            if !arg.contains("://") && is_secret_name(name) && redact_bearer_in_str(arg).is_none() {
                out.push(format!("{name}: ***"));
                continue;
            }
        }
        if let Some(masked) = redact_bearer_in_str(arg) {
            out.push(masked);
            continue;
        }
        if arg.contains("://") {
            out.push(redact_url(arg));
            continue;
        }
        if looks_like_secret_value(arg) {
            out.push("***".into());
            continue;
        }
        out.push(arg.clone());
    }
    out
}

fn is_url_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "url" || k == "endpoint" || k.ends_with("_url") || k.ends_with("_endpoint")
}

fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if k.ends_with("_env") || k == "key_id" || k == "suffix" || k.ends_with("_tokens") || k == "token_count" {
        return false;
    }
    matches!(
        k.as_str(),
        "api_key"
            | "apikey"
            | "secret"
            | "client_secret"
            | "private_key"
            | "password"
            | "passwd"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "bearer_token"
    )
}

pub fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let sanitized = if is_secret_key(k) {
                    match v {
                        Value::String(s) if !s.is_empty() => Value::String("***".into()),
                        _ => v.clone(),
                    }
                } else if is_url_key(k) {
                    match v {
                        Value::String(s) => Value::String(redact_url(s)),
                        _ => sanitize_value(v),
                    }
                } else {
                    sanitize_value(v)
                };
                out.insert(k.clone(), sanitized);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_value).collect()),
        Value::String(s) if s.contains("://") => Value::String(redact_url(s)),
        _ => value.clone(),
    }
}

fn sanitize_mcp_server(server: &Value) -> Value {
    let Some(map) = server.as_object() else {
        return sanitize_value(server);
    };
    let mut out = Map::new();
    for (k, v) in map {
        let val = match k.as_str() {
            "env" | "headers" => {
                if let Some(obj) = v.as_object() {
                    let masked: Map<String, Value> = obj
                        .keys()
                        .map(|ek| (ek.clone(), Value::String("***".into())))
                        .collect();
                    Value::Object(masked)
                } else {
                    sanitize_value(v)
                }
            }
            "args" => {
                if let Some(arr) = v.as_array() {
                    let strings: Vec<String> = arr
                        .iter()
                        .map(|item| item.as_str().unwrap_or("").to_owned())
                        .collect();
                    Value::Array(
                        redact_mcp_args(&strings)
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    )
                } else {
                    sanitize_value(v)
                }
            }
            "url" => match v.as_str() {
                Some(u) => Value::String(redact_url(u)),
                None => sanitize_value(v),
            },
            _ => sanitize_value(v),
        };
        out.insert(k.clone(), val);
    }
    Value::Object(out)
}

pub fn sanitize_mcp(value: &Value) -> Value {
    let mut root = sanitize_value(value);
    if let Some(servers) = root
        .get_mut("config")
        .and_then(|c| c.get_mut("servers"))
        .and_then(Value::as_object_mut)
    {
        for (_, srv) in servers.iter_mut() {
            *srv = sanitize_mcp_server(srv);
        }
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_short_named_secrets() {
        let args: Vec<String> = ["PGPASSWORD=hunter2", "Authorization: Basic abc", "--github-token=x", "C:/tools/a.exe", "LANG=C"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            redact_mcp_args(&args),
            ["PGPASSWORD=***", "Authorization: ***", "--github-token=***", "C:/tools/a.exe", "LANG=C"]
        );
    }

    #[test]
    fn url_redaction_strips_userinfo_and_query() {
        assert_eq!(
            redact_url("https://user:pass123@example.com:8443/sse?token=secret&foo=bar"),
            "https://example.com:8443/sse"
        );
        assert_eq!(
            redact_url("https://apikey@api.example.com/v1/mcp?key=abc#frag"),
            "https://api.example.com/v1/mcp#frag"
        );
        assert_eq!(
            redact_url("http://127.0.0.1:8787/rpc"),
            "http://127.0.0.1:8787/rpc"
        );
        assert_eq!(redact_url("not-a-url"), "not-a-url");
    }

    #[test]
    fn mcp_args_redaction_masks_secrets_without_breaking_paths() {
        let args: Vec<String> = vec![
            "-y",
            "@modelcontextprotocol/server-filesystem",
            "/Users/alice/workspace",
            "--token",
            "my-secret-token",
            "--api-key=abc123456",
            "Authorization: Bearer supersecretvalue",
            "sk-1234567890abcdef1234567890",
            "https://u:p@mcp.example.com/path?auth=xyz",
            "aB3dE6gH9jK2mN5pQ8rS1tU4vW7x",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        let redacted = redact_mcp_args(&args);
        assert_eq!(redacted[0], "-y");
        assert_eq!(redacted[1], "@modelcontextprotocol/server-filesystem");
        assert_eq!(redacted[2], "/Users/alice/workspace");
        assert_eq!(redacted[3], "--token");
        assert_eq!(redacted[4], "***");
        assert_eq!(redacted[5], "--api-key=***");
        assert_eq!(redacted[6], "Authorization: Bearer ***");
        assert_eq!(redacted[7], "***");
        assert_eq!(redacted[8], "https://mcp.example.com/path");
        assert_eq!(redacted[9], "***");
    }

    #[test]
    fn sanitize_mcp_masks_env_headers_args_and_url() {
        let raw = json!({
            "config": {
                "servers": {
                    "demo": {
                        "enabled": true,
                        "command": "npx",
                        "url": "https://user:pw@demo.local/mcp?secret=1",
                        "args": ["--token", "t123", "--api-key=k456", "normal-arg"],
                        "env": {
                            "OPENAI_API_KEY": "sk-real-secret",
                            "DEBUG": "1"
                        },
                        "headers": {
                            "Authorization": "Bearer real-jwt",
                            "X-Custom": "secret-header"
                        }
                    }
                }
            },
            "runtime": {
                "servers": [],
                "tools": []
            }
        });
        let clean = sanitize_mcp(&raw);
        let srv = &clean["config"]["servers"]["demo"];
        assert_eq!(srv["url"], "https://demo.local/mcp");
        assert_eq!(srv["args"], json!(["--token", "***", "--api-key=***", "normal-arg"]));
        assert_eq!(srv["env"], json!({"OPENAI_API_KEY": "***", "DEBUG": "***"}));
        assert_eq!(srv["headers"], json!({"Authorization": "***", "X-Custom": "***"}));
    }

    #[test]
    fn sanitize_value_keeps_env_names_and_masks_keys() {
        let raw = json!({
            "api_key_env": "GEMINI_API_KEY",
            "api_key": "plain-secret",
            "base_url": "https://u:p@api.openai.com/v1?k=1",
            "max_output_tokens": 8192
        });
        let clean = sanitize_value(&raw);
        assert_eq!(clean["api_key_env"], "GEMINI_API_KEY");
        assert_eq!(clean["api_key"], "***");
        assert_eq!(clean["base_url"], "https://api.openai.com/v1");
        assert_eq!(clean["max_output_tokens"], 8192);
    }

    #[test]
    fn timestamp_formatting() {
        assert_eq!(format_timestamp_ms(0), "-");
        assert_eq!(format_timestamp_ms(-10), "-");
        assert_eq!(format_timestamp_ms(1_700_000_000_000), "2023-11-14 22:13:20 UTC");
    }

    #[tokio::test]
    async fn fetch_all_dispatches_all_eleven_rpcs_in_parallel() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            Message,
        };

        // Server intentionally withholds ALL 11 settings replies until all 11 requests
        // arrive on the wire. A sequential implementation deadlocks and times out.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |_req: &Request, mut resp: Response| {
                    resp.headers_mut()
                        .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let (mut sink, mut rx) = ws.split();
            let mut batch: Vec<(Value, String)> = Vec::new();
            while let Some(Ok(Message::Text(raw))) = rx.next().await {
                let req: Value = serde_json::from_str(&raw).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("").to_owned();
                if method == "initialize" {
                    let reply = json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}});
                    sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                    continue;
                }
                batch.push((id, method));
                if batch.len() == 11 {
                    for (req_id, req_method) in batch.drain(..) {
                        let result = if req_method == "features.get" {
                            json!({"active_preset":"balanced","features":{"soft_gate":true}})
                        } else {
                            json!({"method": req_method})
                        };
                        let reply = json!({"jsonrpc":"2.0","id":req_id,"result":result});
                        sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                    }
                }
            }
        });

        let rpc = Rpc::connect(&format!("http://{addr}"), "tok").await.unwrap();
        let snap = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch(&rpc, SettingsSection::All),
        )
        .await
        .expect("settings::fetch must dispatch all 11 RPCs concurrently");

        assert!(matches!(snap.features, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.tiers, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.models, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.decision, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.providers, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.chatgpt, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.claude_channel, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.cache_keepalive, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.mcp, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.devices, Some(RpcResult::Ok(_))));
        assert!(matches!(snap.usage, Some(RpcResult::Ok(_))));
        drop(rpc);
        server.abort();
    }
}
