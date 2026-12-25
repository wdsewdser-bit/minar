use harness_types::{ProviderId, RunId, SessionId, StepId, ThinkingLevel, Tier};
use serde_json::json;

use super::*;

#[test]
fn deepseek_toggleable_rejects_persistent_thinking() {
    let provider = ChatCompletionsProvider::new(ChatCompletionsConfig::deepseek());
    let req = PreparedRequest {
        session_id: SessionId::new("s"),
        run_id: RunId::new("r"),
        step_id: StepId::new("st"),
        provider_id: ProviderId::new("deepseek"),
        model_id: "deepseek-chat".to_owned(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Persistent,
        quota_bucket_id: QuotaBucketId::new("deepseek:api"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 4096,
    };
    assert!(matches!(provider.build_payload(&req), Err(ProviderError::CapabilityUnsupported { .. })));
}
