//! Idle cache protection. Monotonic request-start timestamps; never infer a renewed TTL from completion.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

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
    /// 全局保活间隔（秒），None 表示按 TTL 自动计算 / Global keepalive interval in seconds (None = auto from TTL).
    pub keepalive_interval_secs: Option<u64>,
    /// 按供应商保活间隔（秒）/ Provider ID -> keepalive interval in seconds.
    pub provider_keepalive_intervals: BTreeMap<String, u64>,
    /// 按模型保活间隔（秒）/ Provider ID -> (exact model ID -> keepalive interval in seconds).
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
    /// 校验配置合法性，返回清晰的静态错误信息 / Validate settings and return a clear error message.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_idle_keepalives > 10000
            || self.subagent_max_idle_keepalives > 10000
            || self
                .provider_max_idle_keepalives
                .values()
                .chain(
                    self.model_max_idle_keepalives
                        .values()
                        .flat_map(|m| m.values()),
                )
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
            .any(|t| *t != 0 && !(31..=604800).contains(t))
        {
            return Err("缓存 TTL 必须为 0 或 31~604800 秒 / Cache TTL must be 0 or 31..=604800 seconds");
        }
        if let Some(iv) = self.keepalive_interval_secs {
            if iv < 30 {
                return Err("保活间隔下限为 30 秒 / Keepalive interval must be at least 30 seconds");
            }
            if iv >= 604800 {
                return Err("保活间隔必须小于最大 TTL (604800s) / Keepalive interval must be less than max TTL");
            }
        }
        for (provider, &iv) in &self.provider_keepalive_intervals {
            if iv < 30 {
                return Err("保活间隔下限为 30 秒 / Keepalive interval must be at least 30 seconds");
            }
            if iv >= 604800 {
                return Err("保活间隔必须小于最大 TTL (604800s) / Keepalive interval must be less than max TTL");
            }
            if self.providers.get(provider).is_some_and(|&ttl| ttl > 0 && iv >= ttl) {
                return Err("供应商保活间隔必须小于对应缓存 TTL / Provider keepalive interval must be less than provider TTL");
            }
        }
        for (provider, models) in &self.model_keepalive_intervals {
            for (model, &iv) in models {
                if iv < 30 {
                    return Err("保活间隔下限为 30 秒 / Keepalive interval must be at least 30 seconds");
                }
                if iv >= 604800 {
                    return Err("保活间隔必须小于最大 TTL (604800s) / Keepalive interval must be less than max TTL");
                }
                let ttl = self
                    .models
                    .get(provider)
                    .and_then(|m| m.get(model))
                    .copied()
                    .or_else(|| self.providers.get(provider).copied());
                if ttl.is_some_and(|t| t > 0 && iv >= t) {
                    return Err("模型保活间隔必须小于对应缓存 TTL / Model keepalive interval must be less than model TTL");
                }
            }
        }
        Ok(())
    }
    pub fn valid(&self) -> bool {
        self.validate().is_ok()
    }
    pub fn resolve(
        &self,
        provider: &str,
        model: &str,
        kind: &str,
        explicit_ttl: Option<u64>,
    ) -> Policy {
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
            (
                explicit_ttl.filter(|&t| t > 0).unwrap_or(
                    if matches!(
                        kind,
                        "claude" | "claude-bridge" | "chatgpt" | "codex" | "codex-bridge"
                    ) {
                        3600
                    } else {
                        300
                    },
                ),
                "default",
            )
        };
        let (interval_secs, interval_source) = match self
            .model_keepalive_intervals
            .get(provider)
            .and_then(|m| m.get(model))
            .copied()
            .map(|iv| (iv, "model"))
            .or_else(|| {
                self.provider_keepalive_intervals
                    .get(provider)
                    .copied()
                    .map(|iv| (iv, "provider"))
            })
            .or_else(|| self.keepalive_interval_secs.map(|iv| (iv, "global")))
        {
            // 运行时若继承组合导致间隔 >= TTL 或低于 30s，回退到自动阈值。
            Some((iv, src)) if iv >= 30 && ttl > 0 && iv < ttl => (iv, src),
            _ => (threshold_secs(ttl), "auto"),
        };
        Policy {
            ttl_secs: ttl,
            ttl_source: source.into(),
            interval_secs,
            interval_source: interval_source.into(),
            enabled: self.enabled && ttl > 0,
            max_idle,
            max_idle_source: if self
                .model_max_idle_keepalives
                .get(provider)
                .is_some_and(|m| m.contains_key(model))
            {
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
    /// 运行时有效保活间隔：自定义值需 >= 30s 且 < TTL，否则回退到自动阈值。
    /// Effective keepalive interval: custom value must be >= 30s and < TTL, else auto threshold.
    pub fn effective_interval_secs(&self) -> u64 {
        if self.interval_secs >= 30 && self.ttl_secs > 0 && self.interval_secs < self.ttl_secs {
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
/// 额度唤醒前的缓存余量 / Cache margin required before a quota wake request.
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
    /// 订阅额度等待：距 quota_wait 唤醒（重置+90s）的剩余秒数；None 表示无待唤醒。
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
    pub fn stop(&mut self, reason: &str) { self.paused = Some(reason.into()); }
}

impl Keeper {
    pub fn snapshot(&self, clock: &dyn harness_types::Clock) -> Option<SavedKeeper> {
        let now = crate::clock_util::now(clock);
        let wall = clock.now_ms();
        let at_ms = |at| wall.saturating_sub(now.saturating_duration_since(at).as_millis() as i64);
        let remaining = self.rate_limit_wait_ms(|t| now.saturating_duration_since(t));
        let rate_limit_retry_at_ms = (remaining > 0)
            .then(|| wall.saturating_add(i64::try_from(remaining).unwrap_or(i64::MAX)));
        Some(SavedKeeper { started_ms: at_ms(self.started?), last_attempt_ms: self.last_attempt.map(at_ms),
            rate_limit_retry_at_ms,
            prefix: self.prefix, count: self.count, failures: self.failures, paused: self.paused.clone() })
    }

    pub fn restore(saved: SavedKeeper, clock: &dyn harness_types::Clock, ttl_secs: u64) -> Self {
        let now = crate::clock_util::now(clock);
        let wall = clock.now_ms();
        let age = wall.saturating_sub(saved.started_ms);
        let at = |ms| now.checked_sub(std::time::Duration::from_millis(wall.saturating_sub(ms).max(0) as u64));
        let started = at(saved.started_ms);
        let paused = if age < 0 { Some("clock_changed".into()) }
            else if age as u64 >= ttl_secs.saturating_mul(1000) || started.is_none() { Some("ttl_expired".into()) }
            else { saved.paused };
        let rate_limit_backoff = saved.rate_limit_retry_at_ms
            .filter(|at| *at > wall)
            .map(|at| (now, at.saturating_sub(wall) as u64));
        Self { started, prefix: saved.prefix, count: saved.count, failures: saved.failures,
            paused, last_attempt: saved.last_attempt_ms.and_then(at), rate_limit_backoff, ..Self::default() }
    }

    pub fn stop(&mut self, reason: &str) { self.paused = Some(reason.into()); }

    pub fn apply_probe(
        &mut self,
        started: Instant,
        finished: Instant,
        result: &Result<Probe, harness_types::ProviderError>,
        check_rewrite: bool,
    ) -> bool {
        let cold = check_rewrite && result.as_ref().ok().and_then(|probe| probe.usage.as_ref()).is_some_and(|u| {
            u.cache_read_tokens < self.prefix / 4 && u.cache_write_tokens >= self.prefix.saturating_mul(3) / 4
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
        if cold { self.paused = Some("cache_prefix_rewritten".into()); }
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
        elapsed: impl Fn(Instant) -> std::time::Duration,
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
        // 订阅额度待唤醒期间保活持续到唤醒，不受空闲次数与额度阈值限制。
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
    pub fn next_probe_in_ms(
        &self,
        p: &Policy,
        elapsed: impl Fn(Instant) -> Duration,
    ) -> Option<u64> {
        let age = u64::try_from(elapsed(self.started?).as_millis()).unwrap_or(u64::MAX);
        let interval = p.effective_interval_secs().saturating_mul(1000).saturating_sub(age);
        let backoff = self.rate_limit_wait_ms(elapsed);
        if backoff > 0 && backoff >= p.ttl_secs.saturating_mul(1000).saturating_sub(age) {
            return None;
        }
        Some(interval.max(backoff))
    }

    pub fn due(&self, p: &Policy, running: bool, quota: Option<f64>) -> bool {
        self.due_with(p, running, quota, |t| t.elapsed())
    }
    pub fn due_with(
        &self,
        p: &Policy,
        running: bool,
        quota: Option<f64>,
        elapsed: impl Fn(Instant) -> std::time::Duration,
    ) -> bool {
        self.reason_with(p, running, quota, &elapsed).is_none()
            && self.rate_limit_wait_ms(&elapsed) == 0
            && self
                .started
                .is_some_and(|t| elapsed(t).as_secs() >= p.effective_interval_secs())
            && (self.failures == 0
                || self
                    .last_attempt
                    .is_some_and(|t| elapsed(t).as_secs() >= 5))
            && self.quota_wake_in_secs.is_none_or(|wake| {
                // 唤醒请求本身会续期缓存：缓存能撑到唤醒（含余量）就不 ping。
                self.started.is_some_and(|t| {
                    elapsed(t).as_secs().saturating_add(wake).saturating_add(QUOTA_WAKE_SAFETY_SECS)
                        >= p.ttl_secs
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
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn threshold_anchors_and_bounds() {
        assert_eq!(threshold_secs(300), 245);
        assert_eq!(threshold_secs(3600), 3120);
        for t in 31..=604800 {
            let d = t - threshold_secs(t);
            assert!((30..=480).contains(&d));
        }
    }
    #[tokio::test(start_paused = true)]
    async fn failed_probe_does_not_extend_expiry() {
        let mut settings = Settings::default();
        settings.max_idle_keepalives = 3;
        let p = settings.resolve("a", "m", "anthropic", None);
        let mut k = Keeper::default();
        let start = Instant::now();
        k.baseline(start, 8000, 0);
        tokio::time::advance(Duration::from_secs(245)).await;
        k.probe_finished(Instant::now(), false);
        assert_eq!(k.started, Some(start));
        assert!(!k.due(&p, false, None));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(k.due(&p, false, None));
        tokio::time::advance(Duration::from_secs(50)).await;
        assert!(!k.due(&p, false, None));
    }
    #[tokio::test(start_paused = true)]
    async fn rejected_keepalive_keeps_the_default_slot_but_respects_backoff_and_failure_cap() {
        use harness_types::ProviderError;

        let policy = Settings::default().resolve("p", "m", "claude", None);
        assert_eq!(policy.max_idle, 1);
        let rejection = Err(ProviderError::RateLimited {
            message: "HTTP 429".into(), retry_after_ms: Some(45_000),
        });
        let baseline = Instant::now();
        let mut keeper = Keeper::default();
        keeper.baseline(baseline, 8000, 0);
        tokio::time::advance(Duration::from_secs(policy.effective_interval_secs())).await;
        assert!(keeper.due(&policy, false, None));
        for failure in 1..=policy.max_failures {
            assert!(!keeper.apply_probe(Instant::now(), Instant::now(), &rejection, false));
            assert_eq!((keeper.count, keeper.failures, keeper.started), (0, failure, Some(baseline)));
            tokio::time::advance(Duration::from_millis(44_999)).await;
            assert!(!keeper.due(&policy, false, None));
            tokio::time::advance(Duration::from_millis(1)).await;
            if failure < policy.max_failures {
                assert!(keeper.due(&policy, false, None));
            }
        }
        assert_eq!(keeper.reason(&policy, false, None).as_deref(), Some("failure_limit"));

        keeper.baseline(baseline, 8000, 0);
        keeper.apply_probe(Instant::now(), Instant::now(), &rejection, false);
        tokio::time::advance(Duration::from_secs(45)).await;
        assert!(keeper.due(&policy, false, None));
        assert!(keeper.apply_probe(Instant::now(), Instant::now(), &Ok(Probe::default()), false));
        assert_eq!((keeper.count, keeper.failures), (1, 0));
        assert_eq!(keeper.reason(&policy, false, None).as_deref(), Some("idle_limit"));
    }

    #[test]
    fn rate_limit_backoff_survives_restore_and_honors_reported_delay_from_failure() {
        use harness_types::{ManualClock, ProviderError};

        let mut settings = Settings::default();
        settings.max_idle_keepalives = 4;
        settings.max_consecutive_failures = 4;
        let policy = settings.resolve("p", "m", "claude", None);
        let clock = ManualClock::new(1_000_000);
        let now = || crate::clock_util::now(&clock);
        let elapsed = |at| crate::clock_util::elapsed(&clock, at);
        let baseline = now();
        let mut keeper = Keeper::default();
        keeper.baseline(baseline, 8000, 0);

        clock.advance_ms(3_120_000);
        let start = now();
        assert!(keeper.due_with(&policy, false, None, elapsed));
        clock.advance_ms(18_000); // simulate a slow rejection, not an instant response
        let rate_limit = |retry_after_ms| Err(ProviderError::RateLimited {
            message: "HTTP 429".into(),
            retry_after_ms,
        });
        assert!(!keeper.apply_probe(start, now(), &rate_limit(Some(77_321)), false));
        assert_eq!(keeper.started, Some(baseline));
        assert_eq!(keeper.next_probe_in_ms(&policy, elapsed), Some(77_321));

        clock.advance_ms(10_000);
        let encoded = serde_json::to_string(&keeper.snapshot(&clock).unwrap()).unwrap();
        let saved = serde_json::from_str(&encoded).unwrap();
        let mut keeper = Keeper::restore(saved, &clock, policy.ttl_secs);
        assert_eq!(keeper.next_probe_in_ms(&policy, elapsed), Some(67_321));
        clock.advance_ms(67_320);
        assert!(!keeper.due_with(&policy, false, None, elapsed));
        clock.advance_ms(1);
        assert!(keeper.due_with(&policy, false, None, elapsed));

        // Subsequent confirmed rejection without a deadline: bounded fallback.
        assert!(!keeper.apply_probe(now(), now(), &rate_limit(None), false));
        assert_eq!(keeper.next_probe_in_ms(&policy, elapsed), Some(60_000));
        clock.advance_ms(60_000);
        assert!(keeper.due_with(&policy, false, None, elapsed));
        assert!(!keeper.apply_probe(now(), now(), &rate_limit(Some(u64::MAX)), false));
        assert_eq!(keeper.next_probe_in_ms(&policy, elapsed), None);
        clock.advance_ms(500_000);
        assert!(!keeper.due_with(&policy, false, None, elapsed));
        assert_eq!(keeper.reason_with(&policy, false, None, elapsed).as_deref(), Some("ttl_expired"));
        assert_eq!(keeper.started, Some(baseline));
    }

    #[tokio::test(start_paused = true)]
    async fn child_cache_is_independent_and_one_probe_default() {
        let s = Settings::default();
        let mut p = s.resolve("claude", "haiku", "claude", None);
        p.max_idle = s.subagent_max_idle_keepalives;
        let mut parent = Keeper::default();
        let mut child = Keeper::default();
        parent.baseline(Instant::now(), 9000, 0);
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        child.baseline(Instant::now(), 8000, 0);
        tokio::time::advance(std::time::Duration::from_secs(3060)).await;
        assert!(parent.due(&p, false, None));
        assert!(!child.due(&p, false, None));
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        assert!(child.due(&p, false, None));
        child.probe_finished(Instant::now(), true);
        tokio::time::advance(std::time::Duration::from_secs(3120)).await;
        assert!(!child.due(&p, false, None));
        assert_eq!(child.count, 1);
        child.baseline(Instant::now(), 8000, 0);
        assert_eq!(child.count, 0);
    }
    #[test]
    fn precedence() {
        let mut s = Settings::default();
        assert_eq!(s.resolve("g", "m", "chatgpt", None).ttl_secs, 3600);
        assert_eq!(s.resolve("g", "m", "chatgpt", Some(0)).ttl_secs, 3600);
        s.providers.insert("g".into(), 300);
        s.models
            .entry("g".into())
            .or_default()
            .insert("m".into(), 0);
        let p = s.resolve("g", "m", "chatgpt", None);
        assert_eq!(p.ttl_source, "model");
        assert!(!p.enabled);
        assert_eq!(
            s.resolve("api", "m", "anthropic", Some(3600)).ttl_secs,
            3600
        );
    }
    #[tokio::test(start_paused = true)]
    async fn mock_timeline() {
        let mut settings = Settings::default();
        settings.max_idle_keepalives = 3;
        let p = settings.resolve("a", "m", "anthropic", None);
        let mut k = Keeper::default();
        k.baseline(Instant::now(), 0, 2000);
        let mut calls = 0;
        tokio::time::advance(Duration::from_secs(244)).await;
        assert!(!k.due(&p, false, None));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!k.due(&p, true, None));
        assert!(!k.due(&p, false, Some(90.0)));
        for _ in 0..3 {
            assert!(k.due(&p, false, None));
            calls += 1;
            k.probe_finished(Instant::now(), true);
            tokio::time::advance(Duration::from_secs(245)).await;
        }
        assert_eq!(calls, 3);
        assert_eq!(k.reason(&p, false, None).as_deref(), Some("idle_limit"));
        k.pause("model_changed");
        assert!(!k.due(&p, false, None));
        k.baseline(Instant::now(), 0, 2000);
        assert!(k.started.is_none());
        k.baseline(Instant::now(), 2000, 0);
        tokio::time::advance(Duration::from_secs(300)).await;
        assert!(!k.due(&p, false, None));
        assert_eq!(k.reason(&p, false, None).as_deref(), Some("ttl_expired"));
    }
    #[tokio::test(start_paused = true)]
    async fn fixed_count_reset_zero_and_background() {
        let mut s = Settings::default();
        s.max_idle_keepalives = 0;
        let mut k = Keeper::default();
        k.baseline(Instant::now(), 2000, 0);
        let p = s.resolve("a", "m", "anthropic", None);
        tokio::time::advance(Duration::from_secs(245)).await;
        assert!(!k.due(&p, false, None));
        s.provider_max_idle_keepalives.insert("a".into(), 1);
        s.model_max_idle_keepalives
            .entry("a".into())
            .or_default()
            .insert("m".into(), 2);
        let p = s.resolve("a", "m", "anthropic", None);
        assert_eq!(p.max_idle, 2);
        k.background(true);
        for _ in 0..5 {
            assert!(k.due(&p, false, None));
            k.probe_finished(Instant::now(), true);
            tokio::time::advance(Duration::from_secs(245)).await;
        }
        assert_eq!(k.count, 5);
        k.background(false);
        assert_eq!(k.count, 0);
        k.probe_finished(Instant::now(), true);
        k.baseline(Instant::now(), 2000, 0);
        assert_eq!(k.count, 0);
        assert_eq!(k.failures, 0);
    }
    #[tokio::test(start_paused = true)]
    async fn hour_failures_and_small_prefix() {
        let mut s = Settings::default();
        s.max_idle_keepalives = 3;
        s.providers.insert("a".into(), 3600);
        let p = s.resolve("a", "m", "claude", None);
        let mut k = Keeper::default();
        k.baseline(Instant::now(), 100, 0);
        tokio::time::advance(Duration::from_secs(3120)).await;
        assert!(!k.due(&p, false, None));
        k.baseline(Instant::now(), 2000, 0);
        tokio::time::advance(Duration::from_secs(3119)).await;
        assert!(!k.due(&p, false, None));
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..3 {
            assert!(k.due(&p, false, None));
            k.probe_finished(Instant::now(), false);
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        assert_eq!(k.reason(&p, false, None).as_deref(), Some("failure_limit"));
    }
    #[test]
    fn old_json_deserializes_with_defaults() {
        let legacy = r#"{
            "enabled": true,
            "max_idle_keepalives": 2,
            "subagent_max_idle_keepalives": 1,
            "provider_max_idle_keepalives": {"anthropic": 3},
            "model_max_idle_keepalives": {},
            "min_prefix_tokens": 1024,
            "max_consecutive_failures": 3,
            "max_rate_limit_percent": 90,
            "providers": {"anthropic": 300},
            "models": {}
        }"#;
        let s: Settings = serde_json::from_str(legacy).unwrap();
        assert_eq!(s.keepalive_interval_secs, None);
        assert!(s.provider_keepalive_intervals.is_empty());
        assert!(s.model_keepalive_intervals.is_empty());
        assert!(s.valid());
        let p = s.resolve("anthropic", "m", "anthropic", None);
        assert_eq!(p.interval_secs, 245);
        assert_eq!(p.interval_source, "auto");
    }
    #[test]
    fn interval_precedence_and_runtime_fallback() {
        let mut s = Settings::default();
        s.keepalive_interval_secs = Some(400);
        // Global 400 >= anthropic default 300 -> fallback to auto 245
        let p1 = s.resolve("a", "m", "anthropic", None);
        assert_eq!(p1.effective_interval_secs(), 245);
        assert_eq!(p1.interval_source, "auto");
        // Global 400 < claude default 3600 -> uses global 400
        let p2 = s.resolve("c", "m", "claude", None);
        assert_eq!(p2.effective_interval_secs(), 400);
        assert_eq!(p2.interval_source, "global");
        // Provider override beats global
        s.provider_keepalive_intervals.insert("c".into(), 180);
        let p3 = s.resolve("c", "m", "claude", None);
        assert_eq!(p3.effective_interval_secs(), 180);
        assert_eq!(p3.interval_source, "provider");
        // Model override beats provider
        s.model_keepalive_intervals.entry("c".into()).or_default().insert("m".into(), 90);
        let p4 = s.resolve("c", "m", "claude", None);
        assert_eq!(p4.effective_interval_secs(), 90);
        assert_eq!(p4.interval_source, "model");
        // Inherited provider interval >= model TTL -> fallback to auto
        s.models.entry("c".into()).or_default().insert("short".into(), 120);
        let p5 = s.resolve("c", "short", "claude", None);
        assert_eq!(p5.effective_interval_secs(), threshold_secs(120));
        assert_eq!(p5.interval_source, "auto");
    }
    #[test]
    fn cache_keepalive_full_rewrite_stops_and_survives_restart() {
        let clock = harness_types::ManualClock::new(1000);
        let now = crate::clock_util::now(&clock);
        let mut keeper = Keeper::default();
        keeper.baseline(now, 8000, 0);
        let probe = |read, write| Ok(Probe { usage: Some(harness_types::TokenUsage {
            cache_read_tokens: read, cache_write_tokens: write, ..Default::default()
        }), hit: Some(read > 0), ..Default::default() });
        assert!(keeper.apply_probe(now, now, &probe(7800, 374), true));
        assert!(!keeper.apply_probe(now, now, &probe(100, 7900), true));
        let restored = Keeper::restore(keeper.snapshot(&clock).unwrap(), &clock, 3600);
        assert_eq!(restored.count, 2);
        assert_eq!(restored.failures, 1);
        assert_eq!(restored.paused.as_deref(), Some("cache_prefix_rewritten"));
    }

    #[test]
    fn interval_validation_bounds_and_ttl_check() {
        let mut s = Settings::default();
        s.keepalive_interval_secs = Some(29);
        assert!(s.validate().is_err());
        s.keepalive_interval_secs = Some(604800);
        assert!(s.validate().is_err());
        s.keepalive_interval_secs = Some(30);
        assert!(s.validate().is_ok());

        s.providers.insert("p".into(), 300);
        s.provider_keepalive_intervals.insert("p".into(), 300);
        assert!(s.validate().is_err());
        s.provider_keepalive_intervals.insert("p".into(), 299);
        assert!(s.validate().is_ok());

        s.model_keepalive_intervals.entry("p".into()).or_default().insert("m".into(), 300);
        assert!(s.validate().is_err());
        s.models.entry("p".into()).or_default().insert("m".into(), 600);
        assert!(s.validate().is_ok());
    }
    #[tokio::test(start_paused = true)]
    async fn keeper_uses_custom_interval() {
        let mut s = Settings::default();
        s.max_idle_keepalives = 2;
        s.providers.insert("a".into(), 300);
        s.provider_keepalive_intervals.insert("a".into(), 60);
        let p = s.resolve("a", "m", "anthropic", None);
        assert_eq!(p.effective_interval_secs(), 60);
        let mut k = Keeper::default();
        k.baseline(Instant::now(), 8000, 0);
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(!k.due(&p, false, None));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(k.due(&p, false, None));
        k.probe_finished(Instant::now(), true);
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(!k.due(&p, false, None));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(k.due(&p, false, None));
    }
    #[tokio::test(start_paused = true)]
    async fn quota_wait_keeps_alive_until_wake_and_pings_only_if_cache_expires_first() {
        let mut s = Settings::default();
        s.providers.insert("claude".into(), 3600);
        let p = s.resolve("claude", "m", "claude", None);
        assert_eq!(p.ttl_secs, 3600);
        let mut k = Keeper::default();
        k.baseline(Instant::now(), 5000, 0);
        // 90% 且无待唤醒：保持原有 quota_limit 停止。
        assert_eq!(k.reason(&p, false, Some(90.0)).as_deref(), Some("quota_limit"));
        k.set_quota_wake(Some(4 * 3600));
        assert_eq!(k.reason(&p, false, Some(95.0)), None);
        tokio::time::advance(Duration::from_secs(3120)).await;
        // 缓存会在唤醒前过期：需要 ping。
        assert!(k.due(&p, false, Some(95.0)));
        k.probe_finished(Instant::now(), true);
        // 超过 max_idle(=1) 仍持续保活直到唤醒。
        assert_eq!(k.reason(&p, false, Some(95.0)), None);
        tokio::time::advance(Duration::from_secs(3120)).await;
        // 唤醒在 60s 后：缓存足以撑到唤醒请求，无需 ping，但不停止。
        k.set_quota_wake(Some(60));
        assert!(!k.due(&p, false, Some(95.0)));
        assert_eq!(k.reason(&p, false, Some(95.0)), None);
        // 唤醒在 20 分钟后：缓存会先过期，需要 ping。
        k.set_quota_wake(Some(1200));
        assert!(k.due(&p, false, Some(95.0)));
        // 等待结束后恢复原有限制。
        k.set_quota_wake(None);
        assert_eq!(k.reason(&p, false, Some(95.0)).as_deref(), Some("idle_limit"));
    }
}
