use harness_types::{Block, Message, ModelEvent, NativeItem, Role, ThinkingLevel};
use serde_json::json;

use super::*;
use crate::capabilities::{
    levels_from_thinking_mode, AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode,
    DynamicModelCapabilities, ProviderThinkingMode,
};
use crate::conversation::{message, request};
use crate::stream::{SseEvent, SseEventDecoder};

/// A table with a model of this mode.
fn table_with(model_id: &str, mode: AnthropicThinkingMode) -> CapabilityTable {
    let mut table = CapabilityTable::default();
    let mut entry = table.get("anthropic", "claude-haiku-5-5").unwrap().clone();
    entry.model_id = model_id.to_owned();
    entry.thinking_mode = ProviderThinkingMode::Anthropic(mode);
    entry.supported_thinking_levels = levels_from_thinking_mode(entry.thinking_mode);
    table.register(entry);
    table
}

#[test]
fn the_api_strips_old_thinking_only_while_thinking_is_on() {
    let (off_behavior, max_effort) = (AnthropicOffBehavior::BetweenTools, AnthropicMaxEffort::Max);
    let mut table = table_with("claude-between", AnthropicThinkingMode::Adaptive { off_behavior, max_effort });
    let only_off =
        DynamicModelCapabilities { supported_thinking_levels: Some(vec![ThinkingLevel::Off]), ..Default::default() };
    table.register_or_fold_provider_models(
        "anthropic",
        "anthropic",
        &["claude-no-think".into()],
        &[("claude-no-think".into(), only_off)].into(),
        None,
    );
    let strips = |model_id, level| {
        let config = AnthropicConfig { strip_historical_thinking: true, ..AnthropicConfig::default() };
        let request = PreparedRequest { thinking: level, ..request("anthropic", model_id, vec![]) };
        let payload = build_anthropic_payload_with_options(&request, &config, &table, None).unwrap();
        let edit = &payload["context_management"]["edits"][0]["type"];
        (payload["thinking"]["type"].as_str().unwrap().to_owned(), *edit == "clear_thinking_20251015")
    };
    assert_eq!(strips("claude-between", ThinkingLevel::High), ("adaptive".to_owned(), true));
    assert_eq!(strips("claude-between", ThinkingLevel::Off), ("between_tools".to_owned(), false));
    assert_eq!(strips("claude-no-think", ThinkingLevel::Max), ("disabled".to_owned(), false));
}

#[test]
fn a_thinking_budget_follows_the_level_and_stays_below_the_output_limit() {
    let table = table_with("claude-budgeted-test", AnthropicThinkingMode::Budgeted { allow_disabled: true });
    let thinking = |level, max_output_tokens| {
        let request = request("anthropic", "claude-budgeted-test", vec![]);
        let request = PreparedRequest { thinking: level, max_output_tokens, ..request };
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

fn native(backend: &str, kind: &str, payload: Value) -> NativeItem {
    NativeItem { backend: backend.into(), kind: kind.into(), payload }
}

/// The messages with all of their thinking.
fn converted(messages: &[Message]) -> Vec<Value> {
    let request = request("anthropic", "claude-haiku-5-5", messages.to_vec());
    messages::convert_anthropic_messages(&request, 0, false, false, None).unwrap()
}

#[test]
fn thinking_goes_back_only_as_it_was_signed() {
    let kept = Block::Reasoning { text: "kept".into(), signature: Some("s0".into()) };
    let unsigned = Block::Reasoning { text: "unsigned".into(), signature: Some(String::new()) };
    let mut answer = message(Role::Assistant, vec![kept, unsigned, Block::Text { text: "Done.".into() }]);
    let (thinking, text) = (
        |text: &str, signature: &str| json!({ "type": "thinking", "thinking": text, "signature": signature }),
        json!({ "type": "text", "text": "Done." }),
    );
    let blocks = converted(std::slice::from_ref(&answer))[0]["content"].clone();
    assert_eq!(blocks, json!([thinking("kept", "s0"), text]));

    // What was captured takes the place of the blocks.
    answer.native_items = vec![
        native("anthropic", "thinking", json!({ "thinking": "a", "signature": "s1" })),
        native("anthropic", "thinking", json!({ "thinking": "b", "signature": "" })),
        native("responses", "thinking", json!({ "thinking": "c", "signature": "s2" })),
        native("anthropic", "redacted_thinking", json!({ "data": "opaque" })),
        native("anthropic", "redacted_thinking", json!({ "data": null })),
    ];
    let redacted = json!({ "type": "redacted_thinking", "data": "opaque" });
    assert_eq!(converted(&[answer])[0]["content"], json!([thinking("a", "s1"), redacted, text]));
}

#[test]
fn unsigned_thinking_goes_back_only_to_the_model_that_wrote_it() {
    let unsigned = json!({ "type": "thinking", "thinking": "a", "signature": "" });
    let written_by = |provider: &str, model: &str| {
        let writer = json!({ "provider_id": provider, "model_id": "base", "effective_model_id": model });
        let mut answer = message(Role::Assistant, vec![Block::Text { text: "Done.".into() }]);
        answer.native_items =
            vec![native("anthropic", "request_backend", writer), native("anthropic", "thinking", unsigned.clone())];
        answer
    };
    let mut unknown = written_by("compatible", "deepseek");
    unknown.native_items.remove(0);
    let goes_back = |answer: Message| {
        let config = AnthropicConfig { max_cache_breakpoints: 0, ..AnthropicConfig::default() };
        let request = request("compatible", "deepseek", vec![answer]);
        let payload =
            build_anthropic_payload_with_options(&request, &config, &CapabilityTable::default(), None).unwrap();
        payload["messages"][0]["content"][0] == unsigned
    };
    assert!(goes_back(written_by("compatible", "deepseek")));
    assert!(!goes_back(written_by("compatible", "other")));
    assert!(!goes_back(written_by("anthropic", "deepseek")));
    assert!(!goes_back(unknown));
}

#[test]
fn neighbours_of_one_role_become_one_message_and_questions_stay_apart() {
    let say = |role, text: &str| message(role, vec![Block::Text { text: text.into() }]);
    let result = |id: &str| {
        let (call_id, content) = (id.into(), "ok".into());
        let block = Block::ToolResult { images: vec![], call_id, content, is_error: false, artifact_ref: None };
        message(Role::Tool, vec![block])
    };
    let messages = [
        say(Role::User, "a"),
        say(Role::User, "b"),
        message(Role::User, vec![]),
        say(Role::Assistant, "c"),
        say(Role::Assistant, "d"),
        result("call_1"),
        result("call_2"),
        say(Role::User, "e"),
    ];
    let shape: Vec<(String, usize)> = converted(&messages)
        .iter()
        .map(|msg| (msg["role"].as_str().unwrap().to_owned(), msg["content"].as_array().unwrap().len()))
        .collect();
    let shape: Vec<(&str, usize)> = shape.iter().map(|(role, blocks)| (role.as_str(), *blocks)).collect();
    assert_eq!(shape, [("user", 1), ("user", 1), ("assistant", 2), ("user", 2), ("user", 1)]);
}

#[test]
fn an_answer_that_was_cut_off_keeps_its_thinking() {
    let mut cut_off = message(Role::Assistant, vec![Block::Text { text: "Half".into() }]);
    cut_off.native_items = vec![native("anthropic", "thinking", json!({ "thinking": "a", "signature": "s" }))];
    let blocks = |complete: bool| {
        let request = request("anthropic", "claude-haiku-5-5", vec![Message { complete, ..cut_off.clone() }]);
        let wire = messages::convert_anthropic_messages(&request, 1, true, false, None).unwrap();
        wire[0]["content"].as_array().unwrap().len()
    };
    assert_eq!((blocks(true), blocks(false)), (1, 2));
}

#[test]
fn breakpoints_go_to_the_borders_of_what_repeats() {
    let text = |text: &str| json!({ "type": "text", "text": text });
    let places = |max: usize| {
        let mut tools = [json!({ "name": "a" }), json!({ "name": "b" })];
        let mut system = [text("1"), text("2"), text("3"), text("later")];
        let mut messages = [
            json!({ "role": "user", "content": [text("question")] }),
            json!({ "role": "assistant", "content": [text("answer"), text(" "), { "type": "thinking" }] }),
        ];
        cache::inject_anthropic_cache_breakpoints(&mut tools, &mut system, 3, &mut messages, max, 300);
        let all = tools.iter().chain(&system).chain(messages.iter().flat_map(|msg| msg["content"].as_array().unwrap()));
        all.map(|block| if block["cache_control"].is_object() { 'x' } else { '.' }).collect::<String>()
    };
    // Two tools, four layers of which three are stable, a question, and an answer of three blocks.
    assert_eq!(places(9), ".xx.x..x..");
    assert_eq!(places(2), ".xx.......");
    assert_eq!(places(0), "..........");
}

/// Everything the decoder makes of these events.
fn decode(events: Value) -> Vec<ModelEvent> {
    let mut decoder = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    let mut out = Vec::new();
    for event in events.as_array().unwrap() {
        let event = SseEvent { event: None, data: event.to_string(), id: None, retry_ms: None };
        out.extend(decoder.on_sse_event(event).unwrap());
    }
    out.extend(decoder.on_eof().unwrap());
    out
}

#[test]
fn cache_writes_are_known_once_a_counter_names_them() {
    let usage = |reports: &[Value]| {
        let mut events: Vec<Value> =
            reports.iter().map(|usage| json!({ "type": "message_delta", "usage": usage })).collect();
        events.push(json!({ "type": "message_stop" }));
        let usage = decode(Value::Array(events)).into_iter().find_map(|event| match event {
            ModelEvent::Usage { usage } => Some(usage),
            _ => None,
        });
        usage.unwrap()
    };
    let plain = json!({ "input_tokens": 100, "output_tokens": 10 });
    assert!(!usage(std::slice::from_ref(&plain)).cache_write_known);
    let none_written = usage(&[plain, json!({ "cache_creation_input_tokens": 0 })]);
    assert!(none_written.cache_write_known);
    assert_eq!((none_written.input_tokens, none_written.cache_write_tokens), (100, 0));

    // Some servers name only the parts, and the parts never replace a total that was named.
    let mut parts = json!({ "cache_creation": { "ephemeral_5m_input_tokens": 3, "ephemeral_1h_input_tokens": 4 } });
    let written = usage(&[parts.clone()]);
    assert!(written.cache_write_known);
    assert_eq!((written.cache_write_5m_tokens, written.cache_write_1h_tokens), (Some(3), Some(4)));
    assert_eq!(written.cache_write_tokens, 7);
    parts["cache_creation_input_tokens"] = json!(9);
    assert_eq!(usage(&[parts]).cache_write_tokens, 9);
}

#[test]
fn a_block_is_put_together_from_its_start_and_its_pieces() {
    let start =
        |index: u64, block: Value| json!({ "type": "content_block_start", "index": index, "content_block": block });
    let delta = |index: u64, delta: Value| json!({ "type": "content_block_delta", "index": index, "delta": delta });
    let events = decode(json!([
        { "type": "message_start", "message": { "id": "" } },
        start(0, json!({ "type": "thinking", "thinking": "a", "signature": "s1" })),
        start(1, json!({ "type": "thinking", "thinking": "unsigned" })),
        start(2, json!({ "type": "text", "text": "x" })),
        start(3, json!({ "type": "tool_use", "id": "call_1", "name": "f", "input": { "a": 1 } })),
        start(4, json!({ "type": "tool_use", "id": "call_2", "name": "g", "input": {} })),
        start(5, json!({ "type": "thinking", "thinking": "", "signature": "" })),
        start(6, json!({ "type": "thinking", "thinking": "", "signature": "" })),
        delta(0, json!({ "type": "thinking_delta", "thinking": "b" })),
        delta(0, json!({ "type": "signature_delta", "signature": "s2" })),
        delta(2, json!({ "type": "text_delta", "text": "y" })),
        delta(4, json!({ "type": "input_json_delta", "partial_json": "{\"b\":" })),
        delta(4, json!({ "type": "input_json_delta", "partial_json": "2}" })),
        delta(5, json!({ "type": "thinking_delta", "thinking": "c" })),
        { "type": "content_block_stop", "index": 3 },
        { "type": "message_stop" },
        { "type": "message_stop" },
    ]));
    let call = |id: &str, name: &str, input| ModelEvent::ToolCall { call_id: id.into(), name: name.into(), input };
    let thinking = |text: &str, signature: &str| {
        let payload = json!({ "type": "thinking", "thinking": text, "signature": signature });
        ModelEvent::NativeItemCaptured { item: native("anthropic", "thinking", payload) }
    };
    assert_eq!(
        events,
        [
            ModelEvent::ReasoningDelta { text: "a".into() },
            ModelEvent::ReasoningDelta { text: "unsigned".into() },
            ModelEvent::TextDelta { text: "x".into() },
            ModelEvent::ReasoningDelta { text: "b".into() },
            ModelEvent::TextDelta { text: "y".into() },
            ModelEvent::ReasoningDelta { text: "c".into() },
            call("call_1", "f", json!({ "a": 1 })),
            // What was never closed ends with the message, and the message ends once.
            thinking("ab", "s1s2"),
            call("call_2", "g", json!({ "b": 2 })),
            thinking("c", ""),
            ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
        ]
    );
}

#[test]
fn an_event_without_a_type_has_the_name_of_its_line() {
    let mut decoder = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    assert!(decoder.on_eof().is_err(), "nothing said that the answer is complete");
    let event = SseEvent { event: Some("message_stop".into()), data: "{}".into(), id: None, retry_ms: None };
    assert!(matches!(decoder.on_sse_event(event).unwrap()[..], [ModelEvent::Finished { .. }]));
    assert!(decoder.on_eof().is_ok());
}
