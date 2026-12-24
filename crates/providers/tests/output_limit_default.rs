//! 未知模型默认输出上限写进请求体 / The unknown-model default output cap lands in the request body.
use harness_providers::{
    AnthropicConfig, AnthropicProvider, CapabilityTable, ChatCompletionsConfig, ChatCompletionsProvider,
    ModelCapabilityOverride, ResponsesConfig, ResponsesProvider,
};
use harness_types::*;
use serde_json::json;
use std::collections::BTreeMap;

fn request(max_output_tokens: u64) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("s"),
        run_id: RunId::new("r"),
        step_id: StepId::new("step"),
        provider_id: ProviderId::new("firework"),
        model_id: "@preset/dsk".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("q"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({"tools":[]}),
        max_output_tokens,
    }
}

fn table(global: Option<u64>, per_model: Option<u64>) -> CapabilityTable {
    let mut t = CapabilityTable::default();
    if let Some(n) = global {
        t.set_default_max_output_tokens(n);
    }
    t.register_or_fold_provider_models("firework", "chat_completions", &["@preset/dsk".into()], &BTreeMap::new(), None);
    if let Some(n) = per_model {
        t.apply_override(
            "firework",
            "chat_completions",
            "@preset/dsk",
            &ModelCapabilityOverride { max_output_tokens: Some(n), ..Default::default() },
        );
    }
    t
}

fn resolved(t: &CapabilityTable) -> u64 {
    t.get("firework", "@preset/dsk").unwrap().max_output_tokens
}

#[test]
fn unknown_model_request_bodies_carry_128k_by_default() {
    let n = resolved(&table(None, None));
    assert_eq!(n, 131_072);
    let req = request(n);
    let cc = ChatCompletionsProvider::new(ChatCompletionsConfig::openai()).build_payload(&req).unwrap();
    assert_eq!(cc["max_completion_tokens"], 131_072);
    let ds = ChatCompletionsProvider::new(ChatCompletionsConfig::deepseek()).build_payload(&req).unwrap();
    assert_eq!(ds["max_tokens"], 131_072);
    let rs = ResponsesProvider::new(ResponsesConfig::default()).build_payload(&req).unwrap();
    assert_eq!(rs["max_output_tokens"], 131_072);
    let an = AnthropicProvider::new(AnthropicConfig::default()).build_payload(&req).unwrap();
    assert_eq!(an["max_tokens"], 131_072);
}

#[test]
fn global_change_and_per_model_override_reach_the_request_body() {
    let n = resolved(&table(Some(40_000), None));
    let body = ChatCompletionsProvider::new(ChatCompletionsConfig::deepseek()).build_payload(&request(n)).unwrap();
    assert_eq!(body["max_tokens"], 40_000);
    let n = resolved(&table(Some(40_000), Some(20_000)));
    let body = ChatCompletionsProvider::new(ChatCompletionsConfig::deepseek()).build_payload(&request(n)).unwrap();
    assert_eq!(body["max_tokens"], 20_000);
}
