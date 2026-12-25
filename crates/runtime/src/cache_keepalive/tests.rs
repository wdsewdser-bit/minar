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
    let p = settings.resolve("a", "m", ChannelKind::Anthropic, None);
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

    let policy = Settings::default().resolve("p", "m", ChannelKind::ClaudeSdk, None);
    assert_eq!(policy.max_idle, 1);
    let rejection = Err(ProviderError::RateLimited { message: "HTTP 429".into(), retry_after_ms: Some(45_000) });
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
    let policy = settings.resolve("p", "m", ChannelKind::ClaudeSdk, None);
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
    let rate_limit = |retry_after_ms| Err(ProviderError::RateLimited { message: "HTTP 429".into(), retry_after_ms });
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
    let mut p = s.resolve("claude", "haiku", ChannelKind::ClaudeSdk, None);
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
    assert_eq!(s.resolve("g", "m", ChannelKind::ChatGpt, None).ttl_secs, 3600);
    assert_eq!(s.resolve("g", "m", ChannelKind::ChatGpt, Some(0)).ttl_secs, 3600);
    s.providers.insert("g".into(), 300);
    s.models.entry("g".into()).or_default().insert("m".into(), 0);
    let p = s.resolve("g", "m", ChannelKind::ChatGpt, None);
    assert_eq!(p.ttl_source, "model");
    assert!(!p.enabled);
    assert_eq!(s.resolve("api", "m", ChannelKind::Anthropic, Some(3600)).ttl_secs, 3600);
}
#[tokio::test(start_paused = true)]
async fn mock_timeline() {
    let mut settings = Settings::default();
    settings.max_idle_keepalives = 3;
    let p = settings.resolve("a", "m", ChannelKind::Anthropic, None);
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
    let p = s.resolve("a", "m", ChannelKind::Anthropic, None);
    tokio::time::advance(Duration::from_secs(245)).await;
    assert!(!k.due(&p, false, None));
    s.provider_max_idle_keepalives.insert("a".into(), 1);
    s.model_max_idle_keepalives.entry("a".into()).or_default().insert("m".into(), 2);
    let p = s.resolve("a", "m", ChannelKind::Anthropic, None);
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
    let p = s.resolve("a", "m", ChannelKind::ClaudeSdk, None);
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
    let p = s.resolve("anthropic", "m", ChannelKind::Anthropic, None);
    assert_eq!(p.interval_secs, 245);
    assert_eq!(p.interval_source, "auto");
}
#[test]
fn interval_precedence_and_runtime_fallback() {
    let mut s = Settings::default();
    s.keepalive_interval_secs = Some(400);
    // Global 400 >= anthropic default 300 -> fallback to auto 245
    let p1 = s.resolve("a", "m", ChannelKind::Anthropic, None);
    assert_eq!(p1.effective_interval_secs(), 245);
    assert_eq!(p1.interval_source, "auto");
    // Global 400 < claude default 3600 -> uses global 400
    let p2 = s.resolve("c", "m", ChannelKind::ClaudeSdk, None);
    assert_eq!(p2.effective_interval_secs(), 400);
    assert_eq!(p2.interval_source, "global");
    // Provider override beats global
    s.provider_keepalive_intervals.insert("c".into(), 180);
    let p3 = s.resolve("c", "m", ChannelKind::ClaudeSdk, None);
    assert_eq!(p3.effective_interval_secs(), 180);
    assert_eq!(p3.interval_source, "provider");
    // Model override beats provider
    s.model_keepalive_intervals.entry("c".into()).or_default().insert("m".into(), 90);
    let p4 = s.resolve("c", "m", ChannelKind::ClaudeSdk, None);
    assert_eq!(p4.effective_interval_secs(), 90);
    assert_eq!(p4.interval_source, "model");
    // Inherited provider interval >= model TTL -> fallback to auto
    s.models.entry("c".into()).or_default().insert("short".into(), 120);
    let p5 = s.resolve("c", "short", ChannelKind::ClaudeSdk, None);
    assert_eq!(p5.effective_interval_secs(), threshold_secs(120));
    assert_eq!(p5.interval_source, "auto");
}
#[test]
fn cache_keepalive_full_rewrite_stops_and_survives_restart() {
    let clock = harness_types::ManualClock::new(1000);
    let now = crate::clock_util::now(&clock);
    let mut keeper = Keeper::default();
    keeper.baseline(now, 8000, 0);
    let probe = |read, write| {
        Ok(Probe {
            usage: Some(harness_types::TokenUsage {
                cache_read_tokens: read,
                cache_write_tokens: write,
                ..Default::default()
            }),
            hit: Some(read > 0),
            ..Default::default()
        })
    };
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
    let p = s.resolve("a", "m", ChannelKind::Anthropic, None);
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
    let p = s.resolve("claude", "m", ChannelKind::ClaudeSdk, None);
    assert_eq!(p.ttl_secs, 3600);
    let mut k = Keeper::default();
    k.baseline(Instant::now(), 5000, 0);
    // 90 % used and nothing to wait for: it stops.
    assert_eq!(k.reason(&p, false, Some(90.0)).as_deref(), Some("quota_limit"));
    k.set_quota_wake(Some(4 * 3600));
    assert_eq!(k.reason(&p, false, Some(95.0)), None);
    tokio::time::advance(Duration::from_secs(3120)).await;
    // The cache would expire before the wake.
    assert!(k.due(&p, false, Some(95.0)));
    k.probe_finished(Instant::now(), true);
    // It goes on beyond max_idle (1) until the wake.
    assert_eq!(k.reason(&p, false, Some(95.0)), None);
    tokio::time::advance(Duration::from_secs(3120)).await;
    // The cache lasts until a wake in 60 s: no ping, but no stop either.
    k.set_quota_wake(Some(60));
    assert!(!k.due(&p, false, Some(95.0)));
    assert_eq!(k.reason(&p, false, Some(95.0)), None);
    // It does not last 20 minutes.
    k.set_quota_wake(Some(1200));
    assert!(k.due(&p, false, Some(95.0)));
    // After the wait the limits apply again.
    k.set_quota_wake(None);
    assert_eq!(k.reason(&p, false, Some(95.0)).as_deref(), Some("idle_limit"));
}

#[test]
fn the_status_names_the_reason_and_the_time_left() {
    let clock = harness_types::ManualClock::new(1_000_000);
    let policy = Settings::default().resolve("p", "m", ChannelKind::Anthropic, None);
    assert_eq!((policy.ttl_secs, policy.effective_interval_secs()), (300, 245));
    let mut keeper = Keeper::default();
    let facts = |keeper: &Keeper, running: bool| {
        let status = keeper.status(&clock, &policy, running, None, Some(900_000));
        ["state", "reason", "cache_status", "last_activity_ms", "remaining_ms", "next_at_ms"]
            .map(|key| status[key].clone())
    };
    let expected =
        |state: &str, reason: Option<&str>, cache: &str, activity: i64, left: Option<i64>, next: Option<i64>| {
            use serde_json::json;
            [json!(state), json!(reason), json!(cache), json!(activity), json!(left), json!(next)]
        };
    // Without a baseline only the last use of the cache is known.
    assert_eq!(facts(&keeper, false), expected("stopped", Some("awaiting_baseline"), "unknown", 900_000, None, None));

    keeper.baseline(crate::clock_util::now(&clock), 8000, 0);
    clock.advance_ms(100_000);
    let kept = expected("keeping_alive", None, "warm", 1_000_000, Some(200_000), Some(1_245_000));
    assert_eq!(facts(&keeper, false), kept);
    let in_turn = expected("stopped", Some("turn_running"), "active_turn", 1_000_000, Some(200_000), None);
    assert_eq!(facts(&keeper, true), in_turn);

    clock.advance_ms(200_000);
    let expired = expected("stopped", Some("ttl_expired"), "expired", 1_000_000, Some(0), None);
    assert_eq!(facts(&keeper, false), expired);
    // A turn that has not used the cache yet does not show the lifetime of the turn before it.
    let new_turn = expected("stopped", Some("turn_running"), "active_turn", 1_000_000, None, None);
    assert_eq!(facts(&keeper, true), new_turn);
}
