//! When a window is full.

use harness_context::{effective_context_limit, HandoffAction, HandoffReason};
use harness_types::backend::RequestCapabilities;
use harness_types::features::{ContextLimits, HarnessFeatures};

use crate::support::evaluate_handoff;

#[test]
fn a_ratio_is_met_exactly_at_its_limit_and_a_small_window_does_not_loop() {
    // 40_000 / 100_000 is exactly 0.40_f32: the way from f32 to f64 must not lose it.
    let limits_a =
        ContextLimits { limit_tokens: 100_000, agy_micro_window_ratio: Some(0.40_f32), ..ContextLimits::default() };
    let dec_a = evaluate_handoff(
        &limits_a,
        &RequestCapabilities::agy_cli(),
        &HarnessFeatures::ultra_saver(),
        200_000,
        16_000,
        40_000,
        0,
    );
    assert_eq!(dec_a.effective_limit, 100_000);
    assert_eq!(dec_a.action, HandoffAction::MicroWindowRebuild);

    // 89_999_998 / 100_000_000 is below 90 %, although 0.90_f32 is below 0.90.
    let limits_b = ContextLimits { limit_tokens: 100_000_000, ..ContextLimits::default() };
    let dec_b_below = evaluate_handoff(
        &limits_b,
        &RequestCapabilities::native_api(300),
        &HarnessFeatures::ultra_saver(),
        200_000_000,
        16_000,
        89_999_998,
        0,
    );
    assert_eq!(dec_b_below.action, HandoffAction::Urge);
    let dec_b_exact = evaluate_handoff(
        &limits_b,
        &RequestCapabilities::native_api(300),
        &HarnessFeatures::ultra_saver(),
        200_000_000,
        16_000,
        90_000_000,
        0,
    );
    assert_eq!(dec_b_exact.action, HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold });

    // A small window keeps a limit above zero, or the session would hand off for ever.
    let dec_c = evaluate_handoff(
        &ContextLimits::default(),
        &RequestCapabilities::native_api(300),
        &HarnessFeatures::ultra_saver(),
        24_000,
        4_000,
        100,
        0,
    );
    assert!(dec_c.effective_limit > 0);
    assert_eq!(dec_c.action, HandoffAction::None);
}

#[test]
fn the_context_limit_grows_with_the_model_window_without_a_cliff() {
    let limits = ContextLimits::default();
    // The configured limit caps a large window; a smaller one loses the output and the handoff reserve.
    assert_eq!(effective_context_limit(&limits, 1_000_000, 32_000), 256_000);
    assert_eq!(effective_context_limit(&limits, 200_000, 16_000), 164_000);
    assert_eq!(effective_context_limit(&limits, 10_000, 16_000), 0);
    // One more token never makes the limit smaller, and it never exceeds the window or the configured limit.
    let eff_20000 = effective_context_limit(&limits, 24_000, 4_000);
    let eff_20001 = effective_context_limit(&limits, 24_001, 4_000);
    let eff_21000 = effective_context_limit(&limits, 25_000, 4_000);
    assert_eq!(eff_20000, 15_000);
    assert_eq!(eff_20001, 15_000, "available=20_001 不得跌落到 1");
    assert_eq!(eff_21000, 15_750);
    let mut prev = 0;
    for (idx, available) in (0..=200_000u64).step_by(500).enumerate() {
        let eff = effective_context_limit(&limits, available + 4_000, 4_000);
        assert!(eff <= limits.limit_tokens, "available={}: eff={} > limit={}", available, eff, limits.limit_tokens);
        if available > 0 {
            assert!(eff <= available, "available={}: eff={} > available", available, eff);
        }
        assert!(eff >= prev, "网格非单调(#{} available={}): {} < {}", idx, available, eff, prev);
        prev = eff;
    }
    for available in [0, 1, 19_999, 20_000, 20_001, 20_002, 50_000, 199_999] {
        let eff = effective_context_limit(&limits, available + 4_000, 4_000);
        let eff_next = effective_context_limit(&limits, available + 4_001, 4_000);
        assert!(eff <= limits.limit_tokens);
        if available > 0 {
            assert!(eff <= available);
        }
        assert!(eff_next >= eff, "非单调: eff({})={} > eff({})={}", available, eff, available + 1, eff_next);
    }
}

#[test]
fn handoff_input_usage_includes_cache_read_and_known_write_excludes_output() {
    use harness_context::compute_handoff_input_usage;
    use harness_types::TokenUsage;

    let caps = RequestCapabilities::native_api(100_000);
    let features = HarnessFeatures::default();
    let limits = ContextLimits::default();

    // 5k uncached input + 90k cache_read + 1k output, cache_write_known = false -> 95k input -> ForceHandoff
    let u1 = TokenUsage {
        input_tokens: 5_000,
        output_tokens: 1_000,
        cache_read_tokens: 90_000,
        cache_write_tokens: 4_000,
        reasoning_tokens: None,
        cache_write_known: false,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: None,
    };
    let h1 = compute_handoff_input_usage(&u1);
    assert_eq!(h1.total_input_tokens, 95_000);
    assert!(!h1.cache_write_known);
    let d1 = evaluate_handoff(&limits, &caps, &features, 100_000, 0, h1.total_input_tokens, 0);
    assert_eq!(d1.action, HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold });

    // known cache write 3k added; large output excluded -> 5k + 10k + 3k = 18k -> None
    let u2 = TokenUsage {
        input_tokens: 5_000,
        output_tokens: 90_000,
        cache_read_tokens: 10_000,
        cache_write_tokens: 3_000,
        reasoning_tokens: None,
        cache_write_known: true,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: None,
    };
    let h2 = compute_handoff_input_usage(&u2);
    assert_eq!(h2.total_input_tokens, 18_000);
    assert!(h2.cache_write_known);
    let d2 = evaluate_handoff(&limits, &caps, &features, 100_000, 0, h2.total_input_tokens, 0);
    assert_eq!(d2.action, HandoffAction::None);
}
