use harness_providers::{
    AnthropicConfig, AnthropicProvider, ChatCompletionsConfig, ChatCompletionsProvider,
    ImageResolver, ResponsesConfig, ResponsesProvider,
};
use harness_types::*;
use serde_json::json;
use std::sync::Arc;
struct Resolver;
impl ImageResolver for Resolver {
    fn resolve(&self, _: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        Ok(b"pixels".to_vec())
    }
}
fn request(provider: &str, model: &str) -> PreparedRequest {
    let image = ToolImage {
        blob: BlobRef::from_bytes(b"pixels", "image/png"),
        path: "screenshot.png".into(),
        width: 160,
        height: 120,
    };
    let message = Message {
        id: MessageId::new("tool"),
        seq: 1,
        role: Role::Tool,
        blocks: vec![Block::ToolResult {
            call_id: CallId::new("call"),
            content: "captured".into(),
            is_error: false,
            artifact_ref: None,
            images: vec![image],
        }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    PreparedRequest {
        session_id: SessionId::new("s"),
        run_id: RunId::new("r"),
        step_id: StepId::new("step"),
        provider_id: ProviderId::new(provider),
        model_id: model.into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("q"),
        system_layers: vec![],
        messages: vec![message],
        tools_schema: json!({"tools":[]}),
        max_output_tokens: 1024,
    }
}
#[test]
fn anthropic_tool_result_contains_image_not_encoded_text() {
    let req = request("anthropic", "claude-haiku-5-5");
    let p = AnthropicProvider::new(AnthropicConfig::default())
        .with_image_resolver(Arc::new(Resolver))
        .build_payload(&req)
        .unwrap();
    let c = &p["messages"][0]["content"][0];
    assert_eq!(c["type"], "tool_result");
    assert_eq!(c["content"][0]["text"], "captured");
    assert_eq!(c["content"][1]["type"], "image");
    assert_eq!(c["content"][1]["source"]["data"], "cGl4ZWxz");
    assert!(!serde_json::to_string(&req.messages)
        .unwrap()
        .contains("cGl4ZWxz"));
}
#[test]
fn responses_function_output_contains_typed_input_image() {
    let req = request("openai", "gpt-5");
    let p = ResponsesProvider::new(ResponsesConfig::default())
        .with_image_resolver(Arc::new(Resolver))
        .build_payload(&req)
        .unwrap();
    let item = &p["input"][0];
    assert_eq!(item["type"], "function_call_output");
    assert_eq!(item["call_id"], "call");
    assert_eq!(item["output"][1]["type"], "input_image");
    assert_eq!(
        item["output"][1]["image_url"],
        "data:image/png;base64,cGl4ZWxz"
    );
}
#[test]
fn missing_resolver_is_explicit_not_silent() {
    assert!(AnthropicProvider::new(AnthropicConfig::default())
        .build_payload(&request("anthropic", "claude-haiku-5-5"))
        .is_err());
    assert!(ResponsesProvider::new(ResponsesConfig::default())
        .build_payload(&request("openai", "gpt-5"))
        .is_err());
}
#[test]
fn text_only_chat_downgrades_to_saved_path_and_dimensions() {
    let p = ChatCompletionsProvider::new(ChatCompletionsConfig::default())
        .build_payload(&request("openai", "gpt-5"))
        .unwrap();
    let s = p.to_string();
    assert!(s.contains("模型不可见"));
    assert!(s.contains("160x120"));
    assert!(!s.contains("base64"));
}
