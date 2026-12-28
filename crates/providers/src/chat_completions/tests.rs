use harness_types::{BlobRef, Block, Message, ModelEvent, Role, StopClass, ThinkingLevel, ToolImage};
use serde_json::json;

use super::*;
use crate::conversation::{message, request};
use crate::stream::{SseEvent, SseEventDecoder};
use crate::ImageResolver;

#[test]
fn a_dialect_refuses_what_its_models_cannot_do() {
    let refused = |config: ChatCompletionsConfig, provider: &str, model: &str, thinking: ThinkingLevel| {
        let request = PreparedRequest { thinking, ..request(provider, model, vec![]) };
        match ChatCompletionsProvider::new(config).build_payload(&request) {
            Err(ProviderError::CapabilityUnsupported { capability }) => Some(capability),
            Err(other) => panic!("{other}"),
            Ok(_) => None,
        }
    };
    let deepseek = |model, level| refused(ChatCompletionsConfig::deepseek(), "deepseek", model, level);
    assert!(deepseek("deepseek-chat", ThinkingLevel::Persistent).unwrap().contains("Persistent"));
    assert!(deepseek("deepseek-reasoner", ThinkingLevel::Off).unwrap().contains("always-on"));
    assert_eq!(deepseek("deepseek-reasoner", ThinkingLevel::High), None);
    assert_eq!(deepseek("deepseek-chat", ThinkingLevel::Off), None);
    // A model of one family on the adapter of the other.
    let openai = refused(ChatCompletionsConfig::openai(), "deepseek", "deepseek-chat", ThinkingLevel::High);
    assert!(openai.unwrap().contains("non-OpenAI model"));
    let deepseek = refused(ChatCompletionsConfig::deepseek(), "openai", "gpt-6-astra", ThinkingLevel::High);
    assert!(deepseek.unwrap().contains("non-DeepSeek model"));
}

struct OneByte;

impl ImageResolver for OneByte {
    fn resolve(&self, _blob: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        Ok(vec![1])
    }
}

fn converted(config: &ChatCompletionsConfig, messages: Vec<Message>) -> Vec<Value> {
    let request = PreparedRequest { thinking: ThinkingLevel::High, ..request("provider", "model", messages) };
    messages::convert_chat_messages(&request, config, true, Some(&OneByte)).unwrap()
}

fn text(text: &str) -> Block {
    Block::Text { text: text.into() }
}

#[test]
fn pictures_of_results_stand_behind_all_results_and_before_the_next_message() {
    let result = |id: &str| {
        let picture = ToolImage {
            blob: BlobRef::from_bytes(&[1], "image/png"),
            path: "a.png".into(),
            width: 1,
            height: 1,
            drawn: None,
        };
        let (call_id, content) = (id.into(), "ok".into());
        let block = Block::ToolResult { images: vec![picture], call_id, content, is_error: false, artifact_ref: None };
        message(Role::Tool, vec![block])
    };
    let messages = vec![result("call_1"), result("call_2"), message(Role::Assistant, vec![text("Seen.")])];
    let messages = converted(&ChatCompletionsConfig::openai(), messages);
    let roles: Vec<&str> = messages.iter().map(|msg| msg["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["tool", "tool", "user", "assistant"]);
}

#[test]
fn deepseek_gets_only_the_reasoning_of_a_running_tool_loop_back() {
    let reasoning = || Block::Reasoning { text: "because".into(), signature: None };
    let call = || Block::ToolUse { call_id: "call_1".into(), name: "f".into(), input: json!({}), rationale: None };
    let messages = || {
        vec![
            message(Role::User, vec![text("a")]),
            message(Role::Assistant, vec![reasoning(), call()]),
            message(Role::User, vec![text("b")]),
            message(Role::Assistant, vec![reasoning(), text("Reading.")]),
            message(Role::Assistant, vec![reasoning(), call()]),
        ]
    };
    let replayed = |config: ChatCompletionsConfig| {
        let sent = converted(&config, messages());
        sent.iter().map(|msg| msg["reasoning_content"] == "because").collect::<Vec<bool>>()
    };
    let deepseek = ChatCompletionsConfig { strip_historical_thinking: true, ..ChatCompletionsConfig::deepseek() };
    assert_eq!(replayed(deepseek.clone()), [false, false, false, false, true]);
    let everything = ChatCompletionsConfig { strip_historical_thinking: false, ..deepseek };
    assert_eq!(replayed(everything), [false, true, false, true, true]);
    assert_eq!(replayed(ChatCompletionsConfig::openai()), [false; 5]);
}

#[test]
fn a_refusal_is_shown_once_and_ends_the_answer_for_safety() {
    let mut decoder = ChatCompletionsStreamDecoder::new(QuotaBucketId::new("openai:api"));
    let mut events = Vec::new();
    for choice in [
        json!({ "delta": { "refusal": "I can" } }),
        json!({ "delta": { "refusal": "not" } }),
        json!({ "message": { "refusal": "I cannot help." }, "finish_reason": "stop" }),
    ] {
        let data = json!({ "choices": [choice] }).to_string();
        events.extend(decoder.on_sse_event(SseEvent { event: None, data, id: None, retry_ms: None }).unwrap());
    }
    events.extend(decoder.on_eof().unwrap());
    let shown = |text: &str| ModelEvent::TextDelta { text: text.into() };
    let finish_reason = StopClass::Safety.finish_reason(false).to_owned();
    let end = ModelEvent::Finished { finish_reason, native_finish_reason: Some("stop".into()) };
    assert_eq!(events, [shown("I can"), shown("not"), shown(" help."), end]);
}
