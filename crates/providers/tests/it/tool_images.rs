use harness_providers::capabilities::ModelCapabilityOverride;
use harness_providers::{
    AnthropicConfig, AnthropicProvider, CapabilityTable, ChatCompletionsConfig, ChatCompletionsProvider, ImageResolver,
    ResponsesConfig, ResponsesProvider,
};
use harness_types::*;
use serde_json::{json, Value};
use std::sync::Arc;
struct Resolver;
impl ImageResolver for Resolver {
    fn resolve(&self, _: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        Ok(b"pixels".to_vec())
    }
}

fn screenshot(path: &str) -> ToolImage {
    ToolImage {
        blob: BlobRef::from_bytes(b"pixels", "image/png"),
        path: path.into(),
        width: 160,
        height: 120,
        drawn: None,
    }
}

fn result(call: &str, images: Vec<ToolImage>) -> Block {
    Block::ToolResult {
        call_id: CallId::new(call),
        content: "captured".into(),
        is_error: false,
        artifact_ref: None,
        images,
    }
}

fn message(role: Role, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new("tool"),
        seq: 1,
        role,
        blocks,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }
}

fn request(provider: &str, model: &str) -> PreparedRequest {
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
        messages: vec![message(Role::Tool, vec![result("call", vec![screenshot("screenshot.png")])])],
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
    assert!(!serde_json::to_string(&req.messages).unwrap().contains("cGl4ZWxz"));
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
    assert_eq!(item["output"][1]["image_url"], "data:image/png;base64,cGl4ZWxz");
}
#[test]
fn what_belongs_below_the_pictures_of_a_text_comes_last() {
    let with_text = |provider: &str, model: &str| {
        let beside = Arc::new(BesidePictures { above: "above".into(), below: Some("below") });
        let page = ToolImage { drawn: Some(beside), ..screenshot("page") };
        let mut req = request(provider, model);
        req.messages = vec![message(Role::Tool, vec![result("call", vec![page, screenshot("screenshot.png")])])];
        req
    };
    let told = |content: &Value| -> Vec<String> {
        let parts = content.as_array().unwrap().iter();
        parts.map(|part| part["text"].as_str().unwrap_or("picture").to_owned()).collect()
    };
    let order = ["above", "picture", "picture", "below"];

    let anthropic = AnthropicProvider::new(AnthropicConfig::default()).with_image_resolver(Arc::new(Resolver));
    let sent = anthropic.build_payload(&with_text("anthropic", "claude-opus-5-6")).unwrap();
    assert_eq!(told(&sent["messages"][0]["content"][0]["content"]), order);
    let responses = ResponsesProvider::new(ResponsesConfig::default()).with_image_resolver(Arc::new(Resolver));
    let sent = responses.build_payload(&with_text("openai", "gpt-5")).unwrap();
    assert_eq!(told(&sent["input"][0]["output"]), order);
    let sent = chat(ChatCompletionsConfig::default()).build_payload(&with_text("openai", "gpt-5")).unwrap();
    let pictures = sent["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(told(&pictures["content"])[1..], order[1..]);
}

#[test]
fn missing_resolver_is_explicit_not_silent() {
    assert!(AnthropicProvider::new(AnthropicConfig::default())
        .build_payload(&request("anthropic", "claude-haiku-5-5"))
        .is_err());
    assert!(ResponsesProvider::new(ResponsesConfig::default()).build_payload(&request("openai", "gpt-5")).is_err());
    let chat = ChatCompletionsProvider::new(ChatCompletionsConfig::default());
    assert!(chat.build_payload(&request("openai", "gpt-5")).is_err());
}

fn chat(config: ChatCompletionsConfig) -> ChatCompletionsProvider {
    ChatCompletionsProvider::new(config).with_image_resolver(Arc::new(Resolver))
}

/// The user, or the list of models of the provider, says that this model takes no pictures.
fn without_vision(provider: &str, kind: &str, model: &str) -> CapabilityTable {
    let mut table = CapabilityTable::default();
    let text_only = ModelCapabilityOverride { supports_vision: Some(false), ..Default::default() };
    table.apply_override(provider, kind, model, &text_only);
    table
}

#[test]
fn a_model_without_vision_reads_the_saved_path_and_the_dimensions() {
    let deepseek = chat(ChatCompletionsConfig::deepseek()).build_payload(&request("deepseek", "deepseek-chat"));
    let openai = chat(ChatCompletionsConfig::openai())
        .with_capability_table(without_vision("openai", "chat_completions", "gpt-5"))
        .build_payload(&request("openai", "gpt-5"));
    let responses = ResponsesProvider::new(ResponsesConfig::default())
        .with_image_resolver(Arc::new(Resolver))
        .with_capability_table(without_vision("openai", "responses", "gpt-5"))
        .build_payload(&request("openai", "gpt-5"));
    let anthropic = AnthropicProvider::new(AnthropicConfig::default())
        .with_image_resolver(Arc::new(Resolver))
        .with_capability_table(without_vision("anthropic", "anthropic", "claude-haiku-5-5"))
        .build_payload(&request("anthropic", "claude-haiku-5-5"));
    for (list, payload) in [("messages", deepseek), ("messages", openai), ("input", responses), ("messages", anthropic)]
    {
        let payload = payload.unwrap();
        assert_eq!(payload[list].as_array().unwrap().len(), 1);
        let s = payload.to_string();
        assert!(s.contains("模型不可见"));
        assert!(s.contains("160x120"));
        assert!(!s.contains("base64"));
    }
}

fn chat_messages(messages: Vec<Message>) -> Vec<Value> {
    let request = PreparedRequest { messages, ..request("openai", "gpt-5") };
    let payload = chat(ChatCompletionsConfig::openai()).build_payload(&request).unwrap();
    payload["messages"].as_array().unwrap().clone()
}

fn pictures(paths: &str, count: usize) -> Value {
    let note = format!("<harness_note source=\"tool_images\">\n以上工具结果的图片，依次为：{paths}\n</harness_note>");
    let mut content = vec![json!({"type": "text", "text": note})];
    let picture = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,cGl4ZWxz"}});
    content.resize(1 + count, picture);
    json!({"role": "user", "content": content})
}

#[test]
fn chat_shows_the_pictures_of_a_batch_in_one_user_message_behind_its_last_result() {
    let note = Block::HarnessNote { source: "clock".into(), text: "noon".into() };
    let messages = chat_messages(vec![
        message(Role::Tool, vec![result("a", vec![screenshot("1.png")]), result("b", vec![])]),
        message(Role::Tool, vec![result("c", vec![screenshot("2.png")])]),
        message(Role::User, vec![note]),
        message(Role::Tool, vec![result("d", vec![screenshot("3.png")])]),
    ]);
    let saved =
        |path: &str| format!("captured\n截图已保存：{path}，160x120；图片附在这批工具结果之后，没有附上则模型不可见");
    let tool = |call: &str, content: String| json!({"role": "tool", "tool_call_id": call, "content": content});
    let expected = [
        tool("a", saved("1.png")),
        tool("b", "captured".into()),
        tool("c", saved("2.png")),
        pictures("1.png、2.png", 2),
        json!({"role": "user", "content": "<harness_note source=\"clock\">\nnoon\n</harness_note>"}),
        tool("d", saved("3.png")),
        pictures("3.png", 1),
    ];
    assert_eq!(messages, expected);
}

#[test]
fn chat_puts_the_results_of_a_mixed_message_right_behind_their_calls() {
    let text = Block::Text { text: "Go on.".into() };
    let messages = chat_messages(vec![message(Role::User, vec![text, result("a", vec![screenshot("1.png")])])]);
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["tool_call_id"], "a");
    assert_eq!(messages[1], pictures("1.png", 1));
    assert_eq!(messages[2], json!({"role": "user", "content": "Go on."}));
}
