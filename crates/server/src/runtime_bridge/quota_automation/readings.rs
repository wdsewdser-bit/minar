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

    /// The name of the quota for the user.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Week => "周额度",
            Self::FiveHour => "5 小时额度",
        }
    }

    /// The name of the quota for the model.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Week => "weekly quota",
            Self::FiveHour => "five-hour quota",
        }
    }

    fn minutes(self) -> u64 {
        match self {
            Self::Week => 7 * 24 * 60,
            Self::FiveHour => 5 * 60,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) period: Period,
    /// Percent of the quota.
    pub(super) used: f64,
    pub(super) reset: i64,
}

impl Window {
    /// The reading for the user.
    pub(super) fn reading(self) -> String {
        format!("{}已用 {:.1}%", self.period.label(), self.used)
    }
}

pub(super) fn cached_windows(registry: &ProviderRegistry, account: &QuotaAccount, now: i64) -> Vec<Window> {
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

pub(super) fn cached_windows_for(
    registry: &ProviderRegistry,
    account: &QuotaAccount,
    now: i64,
    usage: QuotaUse,
) -> Vec<Window> {
    // Weekly first, so that a handoff can be written before the five-hour window asks the session to stop.
    [Period::Week, Period::FiveHour]
        .into_iter()
        .filter_map(|period| {
            let (used, reset) = match account {
                QuotaAccount::ClaudeSdk | QuotaAccount::ClaudeCli => claude_reading(registry, period, now, usage),
                QuotaAccount::Gpt(key) => gpt_reading(registry, key, period, now, usage),
                QuotaAccount::AgyGemini | QuotaAccount::AgyArgon => agy_reading(registry, account, period, now, usage),
            }?;
            ((0.0..=100.0).contains(&used) && reset > now).then_some(Window { period, used, reset })
        })
        .collect()
}

/// The percentage used and the time of the reset.
type Reading = (f64, i64);

fn claude_reading(registry: &ProviderRegistry, period: Period, now: i64, usage: QuotaUse) -> Option<Reading> {
    let raw = registry.claude_bridge()?.cached_usage();
    if raw["stale"] != false {
        return None;
    }
    let window = raw["windows"].as_array()?.iter().find(|w| w["id"] == period.id())?;
    if !usage.accepts(window["observed_at_ms"].as_i64(), now) {
        return None;
    }
    Some((window["used_percent"].as_f64()?, window["reset_at_ms"].as_i64()?))
}

fn gpt_reading(registry: &ProviderRegistry, key: &str, period: Period, now: i64, usage: QuotaUse) -> Option<Reading> {
    let quota = registry.chatgpt.quota_snapshot_for_key(key)?;
    let window = quota.windows.iter().find(|w| {
        w.limit_id == "codex"
            && w.window_minutes == period.minutes()
            && now.saturating_sub(w.observed_at_ms) <= 300_000
            && usage.accepts(Some(w.observed_at_ms), now)
    })?;
    Some((window.used_percent, window.reset_at_ms?))
}

fn agy_reading(
    registry: &ProviderRegistry,
    account: &QuotaAccount,
    period: Period,
    now: i64,
    usage: QuotaUse,
) -> Option<Reading> {
    let cache = registry.agy_usage(false)?;
    if cache.stale || !usage.accepts(cache.observed_at_ms, now) {
        return None;
    }
    let quota = cache.snapshot?;
    let bucket = if *account == QuotaAccount::AgyArgon { quota.argon } else { quota.gemini };
    let window = if period == Period::FiveHour { bucket.five_hour } else { bucket.weekly }?;
    Some(((1.0 - window.remaining_fraction) * 100.0, harness_providers::parse_quota_reset_time(&window.reset_time)?))
}
