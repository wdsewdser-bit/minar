//! Codex dynamic rate-limit windows. Missing data stays unknown, never zero.
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub windows: Vec<QuotaWindow>,
    pub observed_at_ms: Option<i64>,
    /// Credit balance snapshot; `None` means never reported (unknown, not "no credits").
    #[serde(default)]
    pub credits: Option<CreditsSnapshot>,
}
/// Each field is `None` when the backend did not report it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreditsSnapshot {
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
    pub balance: Option<String>,
    pub observed_at_ms: i64,
}
impl CreditsSnapshot {
    /// Credits are known usable only if the backend said so explicitly.
    pub fn usable(&self) -> bool {
        self.has_credits == Some(true) || self.unlimited == Some(true)
    }
    fn from_json(value: &serde_json::Value, now: i64) -> Option<Self> {
        let object = value.as_object()?;
        let balance = match object.get("balance") {
            Some(serde_json::Value::String(s)) if !s.is_empty() && s.len() <= 64 => Some(s.clone()),
            Some(serde_json::Value::Number(n)) => Some(n.to_string()),
            _ => None,
        };
        let snapshot = Self {
            has_credits: object.get("has_credits").and_then(|v| v.as_bool()),
            unlimited: object.get("unlimited").and_then(|v| v.as_bool()),
            balance,
            observed_at_ms: now,
        };
        (snapshot.has_credits.is_some() || snapshot.unlimited.is_some() || snapshot.balance.is_some())
            .then_some(snapshot)
    }
    fn from_headers(headers: &HeaderMap, now: i64) -> Option<Self> {
        let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
        let flag = |name: &str| {
            get(name).and_then(|s| match s.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            })
        };
        let snapshot = Self {
            has_credits: flag("x-codex-credits-has-credits"),
            unlimited: flag("x-codex-credits-unlimited"),
            balance: get("x-codex-credits-balance").filter(|s| !s.is_empty() && s.len() <= 64).map(str::to_owned),
            observed_at_ms: now,
        };
        (snapshot.has_credits.is_some() || snapshot.unlimited.is_some() || snapshot.balance.is_some())
            .then_some(snapshot)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub id: String,
    pub limit_id: String,
    pub window_kind: String,
    pub source: String,
    pub used_percent: f64,
    pub reset_at_ms: Option<i64>,
    pub window_minutes: u64,
    pub observed_at_ms: i64,
}
impl QuotaSnapshot {
    fn window(&mut self, limit: &str, kind: &str, minutes: u64, used: f64, reset: Option<i64>, source: &str, now: i64) {
        if minutes == 0 || !used.is_finite() || !(0.0..=100.0).contains(&used) {
            return;
        }
        let normalized = limit.replace('_', "-");
        let limit = normalized.as_str();
        let label = match minutes {
            300 => "5h".into(),
            10080 => "weekly".into(),
            _ => format!("{minutes}m"),
        };
        let id = if limit == "codex" { label } else { format!("{limit}:{label}") };
        let window = QuotaWindow {
            id,
            limit_id: limit.into(),
            window_kind: kind.into(),
            source: source.into(),
            used_percent: used,
            reset_at_ms: reset.filter(|s| *s >= 0).and_then(|s| s.checked_mul(1000)),
            window_minutes: minutes,
            observed_at_ms: now,
        };
        self.windows.retain(|w| !(w.limit_id == limit && w.window_kind == kind));
        self.windows.push(window);
        self.observed_at_ms = Some(now);
    }
    /// backend-client/src/client/rate_limit_resets.rs + client.rs window mapping.
    /// Each /wham/usage is a full snapshot: with a valid window it replaces everything. After a change of plan (Pro has only
    /// the weekly window) no old window stays behind.
    /// Each /wham/usage response is a full snapshot; replace wholesale so a plan change leaves no stale windows.
    pub fn observe_usage(&mut self, value: &serde_json::Value, now: i64) {
        self.observe_credits(CreditsSnapshot::from_json(&value["credits"], now));
        let mut fresh = QuotaSnapshot::default();
        fresh.observe_usage_into(value, now);
        if !fresh.windows.is_empty() {
            // An overlapping request may have sampled before the stream headers.
            // Also reject a lower usage sample from HTTP's cached read for the same reset.
            let mut newer_limits = std::collections::BTreeSet::new();
            for old in &self.windows {
                if old.observed_at_ms > now || (old.observed_at_ms == now && old.source == "chatgpt:response_headers") {
                    newer_limits.insert(old.limit_id.clone());
                }
            }
            self.windows.retain(|old| {
                newer_limits.contains(&old.limit_id)
                    || (old.source == "chatgpt:response_headers"
                        && fresh.windows.iter().any(|new| {
                            old.limit_id == new.limit_id
                                && old.window_kind == new.window_kind
                                && old.window_minutes == new.window_minutes
                                && old.reset_at_ms.is_some()
                                && old.reset_at_ms == new.reset_at_ms
                                && old.used_percent > new.used_percent
                        }))
            });
            fresh.windows.retain(|new| {
                !newer_limits.contains(&new.limit_id)
                    && !self
                        .windows
                        .iter()
                        .any(|old| old.limit_id == new.limit_id && old.window_kind == new.window_kind)
            });
            self.windows.extend(fresh.windows);
            self.observed_at_ms = self.windows.iter().map(|w| w.observed_at_ms).max();
        }
    }
    fn observe_credits(&mut self, credits: Option<CreditsSnapshot>) {
        // Never let an older sample overwrite a newer one (overlapping header/usage reads).
        if let Some(new) = credits {
            if self.credits.as_ref().is_none_or(|old| old.observed_at_ms <= new.observed_at_ms) {
                self.credits = Some(new);
            }
        }
    }
    fn observe_usage_into(&mut self, value: &serde_json::Value, now: i64) {
        self.usage_limit(&value["rate_limit"], "codex", now);
        for extra in value["additional_rate_limits"].as_array().into_iter().flatten() {
            let limit =
                extra["metered_feature"].as_str().or_else(|| extra["limit_name"].as_str()).unwrap_or("codex_other");
            if valid_limit(limit) {
                self.usage_limit(&extra["rate_limit"], limit, now);
            }
        }
    }
    fn usage_limit(&mut self, value: &serde_json::Value, limit: &str, now: i64) {
        for (kind, key) in [("primary", "primary_window"), ("secondary", "secondary_window")] {
            let w = &value[key];
            let used = w["used_percent"].as_f64();
            let minutes = w["limit_window_seconds"].as_u64().filter(|s| *s > 0 && *s % 60 == 0).map(|s| s / 60);
            if let (Some(used), Some(minutes)) = (used, minutes) {
                self.window(limit, kind, minutes, used, w["reset_at"].as_i64(), "chatgpt:/wham/usage", now);
            }
        }
    }
    /// codex-api/src/rate_limits.rs parse_all_rate_limits, including model-specific limits.
    pub fn observe(&mut self, headers: &HeaderMap, now: i64) {
        self.observe_credits(CreditsSnapshot::from_headers(headers, now));
        let mut limits = std::collections::BTreeSet::from(["codex".to_owned()]);
        for name in headers.keys() {
            if let Some(limit) = name.as_str().strip_prefix("x-").and_then(|s| s.strip_suffix("-primary-used-percent"))
            {
                if valid_limit(limit) && limit.starts_with("codex") {
                    limits.insert(limit.into());
                }
            }
        }
        for limit in limits {
            // The headers of this answer replace a limit as a whole: a position they lack (Pro has no 5 hours) keeps no old value.
            // Replace per limit: a slot absent from this response (e.g. Pro has no 5h) must not linger.
            let mut fresh = QuotaSnapshot::default();
            for kind in ["primary", "secondary"] {
                let get = |suffix: &str| {
                    headers.get(format!("x-{}-{kind}-{suffix}", limit.replace('_', "-"))).and_then(|v| v.to_str().ok())
                };
                let used = get("used-percent").and_then(|s| s.parse::<f64>().ok());
                let minutes = get("window-minutes").and_then(|s| s.parse::<u64>().ok());
                if let (Some(used), Some(minutes)) = (used, minutes) {
                    fresh.window(
                        &limit,
                        kind,
                        minutes,
                        used,
                        get("reset-at").and_then(|s| s.parse::<i64>().ok()),
                        "chatgpt:response_headers",
                        now,
                    );
                }
            }
            if !fresh.windows.is_empty() {
                let normalized = limit.replace('_', "-");
                self.windows.retain(|w| w.limit_id != normalized);
                self.windows.extend(fresh.windows);
                self.observed_at_ms = Some(now);
            }
        }
    }
}
fn valid_limit(s: &str) -> bool {
    !s.is_empty() && s.len() <= 100 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
