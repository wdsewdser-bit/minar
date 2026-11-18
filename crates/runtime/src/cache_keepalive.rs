//! Idle cache protection. Monotonic request-start timestamps; never infer a renewed TTL from completion.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
        }
    }
}
impl Settings {
    pub fn valid(&self) -> bool {
        self.max_idle_keepalives <= 10000
            && self.subagent_max_idle_keepalives <= 10000
            && self
                .provider_max_idle_keepalives
                .values()
                .chain(
                    self.model_max_idle_keepalives
                        .values()
                        .flat_map(|m| m.values()),
                )
                .all(|n| *n <= 10000)
            && self.max_consecutive_failures > 0
            && self.max_consecutive_failures <= 100
            && self.max_rate_limit_percent <= 100
            && self
                .providers
                .values()
                .chain(self.models.values().flat_map(|m| m.values()))
                .all(|t| *t == 0 || (31..=604800).contains(t))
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
                explicit_ttl.unwrap_or(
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
        Policy {
            ttl_secs: ttl,
            ttl_source: source.into(),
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
    pub enabled: bool,
    pub max_idle: u32,
    pub max_idle_source: String,
    pub min_prefix: u64,
    pub max_failures: u32,
    pub quota_limit: u8,
    pub blocked_reason: Option<String>,
    pub cache_metrics_note: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub usage: Option<harness_types::TokenUsage>,
    pub cost_usd: Option<f64>,
    pub hit: Option<bool>,
}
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
}
impl Keeper {
    pub fn background(&mut self, active: bool) {
        if self.background_active && !active {
            self.count = 0;
        }
        self.background_active = active;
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
        if p.max_idle == 0 || (!self.background_active && self.count >= p.max_idle) {
            return Some("idle_limit".into());
        }
        if quota.is_some_and(|q| q >= p.quota_limit as f64) {
            return Some("quota_limit".into());
        }
        if elapsed(start).as_secs() >= p.ttl_secs {
            return Some("ttl_expired".into());
        }
        None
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
            && self
                .started
                .is_some_and(|t| elapsed(t).as_secs() >= threshold_secs(p.ttl_secs))
            && (self.failures == 0
                || self
                    .last_attempt
                    .is_some_and(|t| elapsed(t).as_secs() >= 5))
    }
    pub fn probe_finished(&mut self, started: Instant, hit: bool) {
        self.count += 1;
        self.last_attempt = Some(started);
        if hit {
            self.failures = 0;
            self.started = Some(started);
        } else {
            self.failures += 1;
        }
        // Only a confirmed hit renews expiration. Failed probes retry at most every 5s, before the OLD expiry.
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
}
