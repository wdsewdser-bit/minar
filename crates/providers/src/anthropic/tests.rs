use harness_types::{ProviderId, RunId, SessionId, StepId, ThinkingLevel, Tier};
use serde_json::json;

use super::*;
use crate::{AnthropicThinkingMode, ProviderThinkingMode};

fn sample_req(model_id: &str, thinking: ThinkingLevel, max_output_tokens: u64) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("s1"),
        run_id: RunId::new("r1"),
        step_id: StepId::new("st1"),
        provider_id: ProviderId::new("anthropic"),
        model_id: model_id.to_owned(),
        tier: Tier::Med,
        thinking,
        quota_bucket_id: QuotaBucketId::new("anthropic:api"),
        system_layers: vec!["sys".to_owned()],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens,
    }
}

#[test]
fn clear_thinking_omitted_when_thinking_disabled_or_clamped_off() {
    let mut table = CapabilityTable::default();
    table.register_or_fold_provider_models(
        "anthropic",
        "anthropic",
        &["claude-no-think".into()],
        &[(
            "claude-no-think".into(),
            crate::capabilities::DynamicModelCapabilities {
                supported_thinking_levels: Some(vec![ThinkingLevel::Off]),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        None,
    );
    let cfg = AnthropicConfig::default();
    let payload = build_anthropic_payload_with_options(
        &sample_req("claude-no-think", ThinkingLevel::Max, 4096),
        &cfg,
        &table,
        None,
    )
    .unwrap();
    assert_eq!(payload["thinking"]["type"], "disabled");
    assert!(payload.get("context_management").is_none());
}

#[test]
fn a_thinking_budget_follows_the_level_and_stays_below_the_output_limit() {
    let mut table = CapabilityTable::default();
    let mut entry = table.get("anthropic", "claude-haiku-5-5").unwrap().clone();
    entry.model_id = "claude-budgeted-test".to_owned();
    entry.thinking_mode = ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Budgeted { allow_disabled: true });
    entry.supported_thinking_levels = crate::capabilities::levels_from_thinking_mode(entry.thinking_mode);
    table.register(entry);
    let thinking = |level, max_output_tokens| {
        let request = sample_req("claude-budgeted-test", level, max_output_tokens);
        let payload =
            build_anthropic_payload_with_options(&request, &AnthropicConfig::default(), &table, None).unwrap();
        payload["thinking"].clone()
    };
    let enabled = |budget: u64| json!({ "type": "enabled", "budget_tokens": budget, "display": "summarized" });
    assert_eq!(thinking(ThinkingLevel::Low, 32_000), enabled(1_024));
    assert_eq!(thinking(ThinkingLevel::Medium, 32_000), enabled(4_096));
    assert_eq!(thinking(ThinkingLevel::High, 32_000), enabled(8_192));
    assert_eq!(thinking(ThinkingLevel::XHigh, 32_000), enabled(16_384));
    assert_eq!(thinking(ThinkingLevel::Persistent, 32_000), enabled(16_384));
    assert_eq!(thinking(ThinkingLevel::XHigh, 4_096), enabled(4_095));
    // Less than the smallest budget is no thinking.
    assert_eq!(thinking(ThinkingLevel::XHigh, 1_024), json!({ "type": "disabled" }));
    assert_eq!(thinking(ThinkingLevel::Off, 32_000), json!({ "type": "disabled" }));
}

#[test]
fn cache_write_known_reflects_actual_usage_fields() {
    let mut dec = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    dec.update_usage(&json!({"input_tokens": 100, "output_tokens": 10}));
    assert!(!dec.build_token_usage().cache_write_known);

    dec.update_usage(&json!({"cache_creation_input_tokens": 0}));
    assert!(dec.build_token_usage().cache_write_known);
}
