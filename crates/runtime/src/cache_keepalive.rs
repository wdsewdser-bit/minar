//! Idle cache protection. Monotonic request-start timestamps; never infer a renewed TTL from completion.
use harness_types::is_claude_kind;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

const MIN_INTERVAL_SECS: u64 = 30;

/// How long a provider of this kind keeps a prompt cache when nothing says more.
pub fn default_ttl_secs(kind: &str) -> u64 {
    if is_claude_kind(kind) || matches!(kind, "chatgpt" | "codex") {
        3600
    } else {
        300
    }
}
/// One week, the longest cache lifetime a setting may name.
const MAX_TTL_SECS: u64 = 604_800;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub max_idle_keepalives: u32,
    pub subagent_max_idle_keepalives: u32,
    pub provider_max_idle_keepalives: BTreeMap<String, u32>,
    pub model_max_idle_keepalives: BTreeMap<String, BTreeMap<String, u32>>,
    pub min_prefix_tokens: u64,
    pub max_consecutive_failures: u32,
    pub max_rate_limit_percent: u8,
    /// Provider ID -> TTL seconds. Zero disables this provider.
    pub providers: BTreeMap<String, u64>,
    /// Provider ID -> (exact model ID -> TTL seconds). Zero disables this model.
    pub models: BTreeMap<String, BTreeMap<String, u64>>,
    /// Seconds between two keep-alive requests. None: derived from the TTL.
    pub keepalive_interval_secs: Option<u64>,
    /// Provider ID -> seconds between two keep-alive requests.
    pub provider_keepalive_intervals: BTreeMap<String, u64>,
    /// Provider ID -> (exact model ID -> seconds between two keep-alive requests).
    pub model_keepalive_intervals: BTreeMap<String, BTreeMap<String, u64>>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_idle_keepalives: 1,
            min_prefix_tokens: 1024,
            max_consecutive_failures: 3,
            max_rate_limit_percent: 90,
            providers: Default::default(),
            models: Default::default(),
            subagent_max_idle_keepalives: 1,
            provider_max_idle_keepalives: Default::default(),
            model_max_idle_keepalives: Default::default(),
            keepalive_interval_secs: None,
            provider_keepalive_intervals: Default::default(),
            model_keepalive_intervals: Default::default(),
        }
    }
}
impl Settings {
    /// Checks a user's settings. The error text is shown to them as it is.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_idle_keepalives > 10000
            || self.subagent_max_idle_keepalives > 10000
            || self
                .provider_max_idle_keepalives
                .values()
                .chain(self.model_max_idle_keepalives.values().flat_map(|m| m.values()))
                .any(|n| *n > 10000)
        {
            return Err("保活次数上限必须在 0~10000 之间 / max_idle_keepalives must be <= 10000");
        }
        if self.max_consecutive_failures == 0 || self.max_consecutive_failures > 100 {
            return Err("连续失败上限必须在 1~100 之间 / max_consecutive_failures must be 1..=100");
        }
        if self.max_rate_limit_percent > 100 {
            return Err("额度停止阈值必须在 0~100 之间 / max_rate_limit_percent must be <= 100");
        }
        if self
            .providers
            .values()
            .chain(self.models.values().flat_map(|m| m.values()))
            .any(|t| *t != 0 && !(MIN_INTERVAL_SECS + 1..=MAX_TTL_SECS).contains(t))
        {
            return Err("缓存 TTL 必须为 0 或 31~604800 秒 / Cache TTL must be 0 or 31..=604800 seconds");
        }
        if let Some(iv) = self.keepalive_interval_secs {
            check_interval(iv)?;
        }
        for (provider, &iv) in &self.provider_keepalive_intervals {
            check_interval(iv)?;
            if self.providers.get(provider).is_some_and(|&ttl| ttl > 0 && iv >= ttl) {
                return Err(
                    "供应商保活间隔必须小于对应缓存 TTL / Provider keepalive interval must be less than provider TTL",
                );
            }
        }
        for (provider, models) in &self.model_keepalive_intervals {
            for (model, &iv) in models {
                check_interval(iv)?;
                let ttl = self
                    .models
                    .get(provider)
                    .and_then(|m| m.get(model))
                    .copied()
                    .or_else(|| self.providers.get(provider).copied());
                if ttl.is_some_and(|t| t > 0 && iv >= t) {
                    return Err(
                        "模型保活间隔必须小于对应缓存 TTL / Model keepalive interval must be less than model TTL",
                    );
                }
            }
        }
        Ok(())
    }
    pub fn valid(&self) -> bool {
        self.validate().is_ok()
    }
    pub fn resolve(&self, provider: &str, model: &str, kind: &str, explicit_ttl: Option<u64>) -> Policy {
        let max_idle = self
            .model_max_idle_keepalives
            .get(provider)
            .and_then(|m| m.get(model))
            .copied()
            .or_else(|| self.provider_max_idle_keepalives.get(provider).copied())
            .unwrap_or(self.max_idle_keepalives);
        let (ttl, source) = if let Some(t) = self.models.get(provider).and_then(|m| m.get(model)) {
            (*t, "model")
        } else if let Some(t) = self.providers.get(provider) {
            (*t, "provider")
        } else {
            (explicit_ttl.filter(|&t| t > 0).unwrap_or_else(|| default_ttl_secs(kind)), "default")
        };
        let (interval_secs, interval_source) = match self
            .model_keepalive_intervals
            .get(provider)
            .and_then(|m| m.get(model))
            .copied()
            .map(|iv| (iv, "model"))
            .or_else(|| self.provider_keepalive_intervals.get(provider).copied().map(|iv| (iv, "provider")))
            .or_else(|| self.keepalive_interval_secs.map(|iv| (iv, "global")))
        {
            // An inherited interval and a TTL from another level can contradict each other: then the interval
            // follows from the TTL.
            Some((iv, src)) if iv >= MIN_INTERVAL_SECS && ttl > 0 && iv < ttl => (iv, src),
            _ => (threshold_secs(ttl), "auto"),
        };
        Policy {
            ttl_secs: ttl,
            ttl_source: source.into(),
            interval_secs,
            interval_source: interval_source.into(),
            enabled: self.enabled && ttl > 0,
            max_idle,
            max_idle_source: if self.model_max_idle_keepalives.get(provider).is_some_and(|m| m.contains_key(model)) {
                "model"
            } else if self.provider_max_idle_keepalives.contains_key(provider) {
                "provider"
            } else {
                "default"
            }
            .into(),
            min_prefix: self.min_prefix_tokens,
            max_failures: self.max_consecutive_failures,
            quota_limit: self.max_rate_limit_percent,
            blocked_reason: None,
            cache_metrics_note: None,
        }
    }
}
fn check_interval(secs: u64) -> Result<(), &'static str> {
    if secs < MIN_INTERVAL_SECS {
        return Err("保活间隔下限为 30 秒 / Keepalive interval must be at least 30 seconds");
    }
    if secs >= MAX_TTL_SECS {
        return Err("保活间隔必须小于最大 TTL (604800s) / Keepalive interval must be less than max TTL");
    }
    Ok(())
}
/// Linear interpolation through (300,55) and (3600,480), clamped to 30..480s.
/// Integer arithmetic is conservative; exact anchors: 245s and 3120s.
pub fn threshold_secs(ttl: u64) -> u64 {
    let margin = (55i128 + (ttl as i128 - 300) * 425 / 3300).clamp(30, 480) as u64;
    ttl.saturating_sub(margin).max(1)
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub ttl_secs: u64,
    pub ttl_source: String,
    pub interval_secs: u64,
    pub interval_source: String,
    pub enabled: bool,
    pub max_idle: u32,
    pub max_idle_source: String,
    pub min_prefix: u64,
    pub max_failures: u32,
    pub quota_limit: u8,
    pub blocked_reason: Option<String>,
    pub cache_metrics_note: Option<String>,
}
impl Policy {
    /// Seconds between two keep-alive requests: the custom value where the TTL allows it.
    pub fn effective_interval_secs(&self) -> u64 {
        if self.interval_secs >= MIN_INTERVAL_SECS && self.ttl_secs > 0 && self.interval_secs < self.ttl_secs {
            self.interval_secs
        } else {
            threshold_secs(self.ttl_secs)
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub usage: Option<harness_types::TokenUsage>,
    pub cost_usd: Option<f64>,
    pub hit: Option<bool>,
}
/// The cache must outlive the wake by this much; otherwise it gets a ping before.
pub const QUOTA_WAKE_SAFETY_SECS: u64 = 120;
const RATE_LIMIT_FALLBACK_MS: u64 = 30_000;
#[derive(Default, Debug)]
pub struct Keeper {
    pub started: Option<Instant>,
    pub prefix: u64,
    pub count: u32,
    pub failures: u32,
    pub paused: Option<String>,
    pub require_hit: bool,
    pub background_active: bool,
    pub last_attempt: Option<Instant>,
    /// (Observed rejection time, minimum delay). Never renews the cache TTL.
    rate_limit_backoff: Option<(Instant, u64)>,
    /// Seconds until a pending subscription quota wake (reset + 90s); None when not waiting.
    pub quota_wake_in_secs: Option<u64>,
}
/// Durable wall-clock timestamps, never process-local Instant values.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedKeeper {
    pub started_ms: i64,
    last_attempt_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rate_limit_retry_at_ms: Option<i64>,
    prefix: u64,
    count: u32,
    failures: u32,
    paused: Option<String>,
}

impl SavedKeeper {
    pub fn stop(&mut self, reason: &str) {
        self.paused = Some(reason.into());
    }
}

impl Keeper {
    pub fn snapshot(&self, clock: &dyn harness_types::Clock) -> Option<SavedKeeper> {
        let now = crate::clock_util::now(clock);
        let wall = clock.now_ms();
        let at_ms = |at| wall.saturating_sub(now.saturating_duration_since(at).as_millis() as i64);
        let remaining = self.rate_limit_wait_ms(|t| now.saturating_duration_since(t));
        let rate_limit_retry_at_ms =
            (remaining > 0).then(|| wall.saturating_add(i64::try_from(remaining).unwrap_or(i64::MAX)));
        Some(SavedKeeper {
            started_ms: at_ms(self.started?),
            last_attempt_ms: self.last_attempt.map(at_ms),
            rate_limit_retry_at_ms,
            prefix: self.prefix,
            count: self.count,
            failures: self.failures,
            paused: self.paused.clone(),
        })
    }

    pub fn restore(saved: SavedKeeper, clock: &dyn harness_types::Clock, ttl_secs: u64) -> Self {
        let now = crate::clock_util::now(clock);
        let wall = clock.now_ms();
        let age = wall.saturating_sub(saved.started_ms);
        let at = |ms| now.checked_sub(Duration::from_millis(wall.saturating_sub(ms).max(0) as u64));
        let started = at(saved.started_ms);
        let paused = if age < 0 {
            Some("clock_changed".into())
        } else if age as u64 >= ttl_secs.saturating_mul(1000) || started.is_none() {
            Some("ttl_expired".into())
        } else {
            saved.paused
        };
        let rate_limit_backoff =
            saved.rate_limit_retry_at_ms.filter(|at| *at > wall).map(|at| (now, at.saturating_sub(wall) as u64));
        Self {
            started,
            prefix: saved.prefix,
            count: saved.count,
            failures: saved.failures,
            paused,
            last_attempt: saved.last_attempt_ms.and_then(at),
            rate_limit_backoff,
            ..Self::default()
        }
    }

    pub fn stop(&mut self, reason: &str) {
        self.paused = Some(reason.into());
    }

    pub fn apply_probe(
        &mut self,
        started: Instant,
        finished: Instant,
        result: &Result<Probe, harness_types::ProviderError>,
        check_rewrite: bool,
    ) -> bool {
        let cold = check_rewrite
            && result.as_ref().ok().and_then(|probe| probe.usage.as_ref()).is_some_and(|u| {
                u.cache_read_tokens < self.prefix / 4
                    && u.cache_write_tokens >= self.prefix.saturating_mul(3) / 4
                    && u.cache_write_tokens > 500
            });
        if let Err(harness_types::ProviderError::CapabilityUnsupported { capability }) = result {
            if let Some(reason) = match capability.as_str() {
                "cache_prefix_changed" => Some("cache_prefix_changed"),
                "cache_ttl_expired" => Some("ttl_expired"),
                _ => None,
            } {
                self.stop(reason);
                return false;
            }
        }
        let hit = !cold && result.as_ref().is_ok_and(|r| r.hit.unwrap_or(true));
        if let Err(harness_types::ProviderError::RateLimited { retry_after_ms, .. }) = result {
            // A confirmed rejection is an attempt (backoff and failure cap), not an idle
            // renewal. An ambiguous failure or a paid miss still spends the idle slot.
            self.last_attempt = Some(started);
            self.failures += 1;
            // Use the existing failure streak to bound fallback to 30/60/120s.
            // A provider-reported deadline may be longer; the original TTL still wins.
            let fallback = RATE_LIMIT_FALLBACK_MS << self.failures.saturating_sub(1).min(2);
            let delay = retry_after_ms.filter(|ms| *ms > 0).unwrap_or(fallback);
            self.rate_limit_backoff = Some((finished, delay));
        } else {
            self.probe_finished(started, hit);
        }
        if cold {
            self.paused = Some("cache_prefix_rewritten".into());
        }
        hit
    }

    pub fn background(&mut self, active: bool) {
        if self.background_active && !active {
            self.count = 0;
        }
        self.background_active = active;
    }
    pub fn set_quota_wake(&mut self, wake_in_secs: Option<u64>) {
        self.quota_wake_in_secs = wake_in_secs;
    }
    pub fn pause(&mut self, reason: &str) {
        self.paused = Some(reason.into());
        self.require_hit = true;
        self.started = None;
    }
    pub fn baseline(&mut self, started: Instant, read: u64, write: u64) {
        if self.require_hit && read == 0 {
            return;
        }
        self.started = Some(started);
        self.prefix = read.saturating_add(write);
        self.count = 0;
        self.failures = 0;
        self.last_attempt = None;
        self.rate_limit_backoff = None;
        self.paused = None;
        self.require_hit = false;
    }
    pub fn reason(&self, p: &Policy, running: bool, quota: Option<f64>) -> Option<String> {
        self.reason_with(p, running, quota, |t| t.elapsed())
    }
    pub fn reason_with(
        &self,
        p: &Policy,
        running: bool,
        quota: Option<f64>,
        elapsed: impl Fn(Instant) -> Duration,
    ) -> Option<String> {
        if let Some(r) = &p.blocked_reason {
            return Some(r.clone());
        }
        if !p.enabled {
            return Some("disabled".into());
        }
        if let Some(r) = &self.paused {
            return Some(r.clone());
        }
        let Some(start) = self.started else {
            return Some("awaiting_baseline".into());
        };
        if running {
            return Some("turn_running".into());
        }
        if self.prefix < p.min_prefix {
            return Some("prefix_too_small".into());
        }
        if self.failures >= p.max_failures {
            return Some("failure_limit".into());
        }
        // A session that waits for its quota keeps the cache until the wake, whatever the idle and quota limits say.
        let waiting = self.quota_wake_in_secs.is_some();
        if p.max_idle == 0 || (!waiting && !self.background_active && self.count >= p.max_idle) {
            return Some("idle_limit".into());
        }
        if !waiting && quota.is_some_and(|q| q >= p.quota_limit as f64) {
            return Some("quota_limit".into());
        }
        if elapsed(start).as_secs() >= p.ttl_secs {
            return Some("ttl_expired".into());
        }
        None
    }
    fn rate_limit_wait_ms(&self, elapsed: impl Fn(Instant) -> Duration) -> u64 {
        self.rate_limit_backoff.map_or(0, |(since, delay)| {
            delay.saturating_sub(u64::try_from(elapsed(since).as_millis()).unwrap_or(u64::MAX))
        })
    }

    /// Status forecast only. The due check still applies quota and cache policy.
    pub fn next_probe_in_ms(&self, p: &Policy, elapsed: impl Fn(Instant) -> Duration) -> Option<u64> {
        let age = u64::try_from(elapsed(self.started?).as_millis()).unwrap_or(u64::MAX);
        let interval = p.effective_interval_secs().saturating_mul(1000).saturating_sub(age);
        let backoff = self.rate_limit_wait_ms(elapsed);
        if backoff > 0 && backoff >= p.ttl_secs.saturating_mul(1000).saturating_sub(age) {
            return None;
        }
        Some(interval.max(backoff))
    }

    /// What the page shows of this keeper: whether the cache is kept, why not, and until when it lasts.
    /// `last_activity_ms` is the last use of the cache, for a keeper that has no baseline.
    pub fn status(
        &self,
        clock: &dyn harness_types::Clock,
        p: &Policy,
        running: bool,
        quota: Option<f64>,
        last_activity_ms: Option<i64>,
    ) -> serde_json::Value {
        let elapsed = |at| crate::clock_util::elapsed(clock, at);
        let now_ms = clock.now_ms();
        let ttl_ms = (p.ttl_secs as i64).saturating_mul(1000);
        let started_ms = self.started.map(|at| now_ms.saturating_sub(elapsed(at).as_millis() as i64));
        // During a turn, a lifetime that ended before it says nothing: no time until the turn has used the cache.
        let expires_at_ms = started_ms
            .filter(|_| ttl_ms > 0)
            .map(|at| at.saturating_add(ttl_ms))
            .filter(|expires_at| !running || *expires_at > now_ms);
        let remaining_ms = expires_at_ms.map(|expires_at| (expires_at - now_ms).max(0));
        let cache_status = match remaining_ms {
            _ if running => "active_turn",
            Some(ms) if ms > 0 => "warm",
            Some(_) => "expired",
            None => "unknown",
        };
        let reason = self.reason_with(p, running, quota, elapsed);
        let next_at_ms = self
            .next_probe_in_ms(p, elapsed)
            .filter(|_| reason.is_none())
            .map(|ms| now_ms.saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)));
        serde_json::json!({
            "state": if reason.is_none() { "keeping_alive" } else { "stopped" },
            "reason": reason,
            "turn_running": running,
            "cache_status": cache_status,
            "last_activity_ms": started_ms.or(last_activity_ms),
            "ttl_ms": ttl_ms,
            "expires_at_ms": expires_at_ms,
            "remaining_ms": remaining_ms,
            "next_at_ms": next_at_ms,
            "ttl_secs": p.ttl_secs,
            "ttl_source": p.ttl_source,
            "interval_secs": p.effective_interval_secs(),
            "interval_source": p.interval_source,
            "max_idle_keepalives": p.max_idle,
            "max_idle_source": p.max_idle_source,
            "cache_metrics_note": p.cache_metrics_note,
            "count": self.count,
            "failures": self.failures,
            "background_active": self.background_active,
            "quota_wake_in_secs": self.quota_wake_in_secs,
        })
    }

    pub fn due(&self, p: &Policy, running: bool, quota: Option<f64>) -> bool {
        self.due_with(p, running, quota, |t| t.elapsed())
    }
    pub fn due_with(
        &self,
        p: &Policy,
        running: bool,
        quota: Option<f64>,
        elapsed: impl Fn(Instant) -> Duration,
    ) -> bool {
        self.reason_with(p, running, quota, &elapsed).is_none()
            && self.rate_limit_wait_ms(&elapsed) == 0
            && self.started.is_some_and(|t| elapsed(t).as_secs() >= p.effective_interval_secs())
            && (self.failures == 0 || self.last_attempt.is_some_and(|t| elapsed(t).as_secs() >= 5))
            && self.quota_wake_in_secs.is_none_or(|wake| {
                // The wake renews the cache itself: no ping if the cache lasts until then.
                self.started.is_some_and(|t| {
                    elapsed(t).as_secs().saturating_add(wake).saturating_add(QUOTA_WAKE_SAFETY_SECS) >= p.ttl_secs
                })
            })
    }
    pub fn probe_finished(&mut self, started: Instant, hit: bool) {
        self.count += 1;
        self.last_attempt = Some(started);
        self.rate_limit_backoff = None;
        if hit {
            self.failures = 0;
            self.started = Some(started);
        } else {
            self.failures += 1;
        }
        // Only a confirmed hit renews expiration. Ordinary failures retain the 5s retry floor.
    }
}

#[cfg(test)]
mod tests;
