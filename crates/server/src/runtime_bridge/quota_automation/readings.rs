//! The last known readings of the five-hour and the weekly window of an account.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Period {
    Week,
    FiveHour,
}

impl Period {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Week => "seven_day",
            Self::FiveHour => "five_hour",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Week => "周额度",
            Self::FiveHour => "5 小时额度",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) period: Period,
    pub(super) used: f64,
    pub(super) reset: i64,
}

pub(super) fn cached_windows(registry: &ProviderRegistry, account: &str, now: i64) -> Vec<Window> {
    cached_windows_for(registry, account, now, QuotaUse::Automation)
}

#[derive(Clone, Copy)]
pub(super) enum QuotaUse {
    Automation,
    Keeper,
}

impl QuotaUse {
    // A stale notice must not permanently retire a keeper. Use each window's own
    // sample, not the last report time: weekly updates can retain an older 5h row.
    pub(super) fn accepts(self, observed: Option<i64>, now: i64) -> bool {
        matches!(self, Self::Automation)
            || observed.is_some_and(|at| (-5_000..=300_000).contains(&now.saturating_sub(at)))
    }
}

pub(super) fn cached_windows_for(registry: &ProviderRegistry, account: &str, now: i64, usage: QuotaUse) -> Vec<Window> {
    let mut windows = Vec::new();
    // Inspect weekly first, so a handoff can be written before the 5h stop request.
    for period in [Period::Week, Period::FiveHour] {
        let sample = if account.starts_with("claude:") {
            registry.claude_bridge().and_then(|b| {
                let raw = b.cached_usage();
                if raw["stale"] != false {
                    return None;
                }
                let w = raw["windows"].as_array()?.iter().find(|w| w["id"] == period.id())?;
                if !usage.accepts(w["observed_at_ms"].as_i64(), now) {
                    return None;
                }
                Some((w["used_percent"].as_f64()?, w["reset_at_ms"].as_i64()?))
            })
        } else if let Some(key) = account.strip_prefix("gpt:") {
            let Some(quota) = registry.chatgpt.quota_snapshot_for_key(key) else { continue };
            let length = if period == Period::FiveHour { 300 } else { 10080 };
            quota
                .windows
                .iter()
                .find(|w| {
                    w.limit_id == "codex"
                        && w.window_minutes == length
                        && now.saturating_sub(w.observed_at_ms) <= 300_000
                        && usage.accepts(Some(w.observed_at_ms), now)
                })
                .and_then(|w| Some((w.used_percent, w.reset_at_ms?)))
        } else if account.starts_with("agy:") {
            registry.agy_usage(false).and_then(|cache| {
                if cache.stale || !usage.accepts(cache.observed_at_ms, now) {
                    return None;
                }
                let snap = cache.snapshot?;
                let bucket = if account == "agy:argon" { snap.argon } else { snap.gemini };
                let w = if period == Period::FiveHour { bucket.five_hour } else { bucket.weekly }?;
                Some(((1.0 - w.remaining_fraction) * 100.0, harness_providers::parse_quota_reset_time(&w.reset_time)?))
            })
        } else {
            None
        };
        if let Some((used, reset)) = sample.filter(|(used, reset)| (0.0..=100.0).contains(used) && *reset > now) {
            windows.push(Window { period, used, reset });
        }
    }
    windows
}
