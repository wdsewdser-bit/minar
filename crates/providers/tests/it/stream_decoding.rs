//! What each stream decoder makes of whole SSE events, including the ones compatible servers get wrong.

use harness_providers::chat_completions::ChatCompletionsStreamDecoder;
use harness_providers::gemini_native::GeminiNativeStreamDecoder;
use harness_providers::responses::ResponsesStreamDecoder;
use harness_providers::stream::{SseEvent, SseEventDecoder};
use harness_providers::AnthropicStreamDecoder;
use harness_types::{invalid_tool_arguments, ModelEvent, ProviderError, QuotaBucketId};
use serde_json::{json, Value};

/// Feeds the events to the decoder and then ends the stream.
fn decode(mut decoder: impl SseEventDecoder, frames: &[Value]) -> Result<Vec<ModelEvent>, ProviderError> {
    let mut events = Vec::new();
    for frame in frames {
        let data = frame.as_str().map_or_else(|| frame.to_string(), str::to_owned);
        events.extend(decoder.on_sse_event(SseEvent { event: None, data, id: None, retry_ms: None })?);
    }
    events.extend(decoder.on_eof()?);
    Ok(events)
}

fn anthropic(frames: &[Value]) -> Vec<ModelEvent> {
    decode(AnthropicStreamDecoder::new(QuotaBucketId::new("test")), frames).unwrap()
}

fn responses(frames: &[Value]) -> Vec<ModelEvent> {
    decode(ResponsesStreamDecoder::new(QuotaBucketId::new("test")), frames).unwrap()
}

fn chat(frames: &[Value]) -> Vec<ModelEvent> {
    decode(ChatCompletionsStreamDecoder::new(QuotaBucketId::new("test")), frames).unwrap()
}

fn gemini(frames: &[Value]) -> Vec<ModelEvent> {
    decode(GeminiNativeStreamDecoder::new(QuotaBucketId::new("test")), frames).unwrap()
}

fn tool_calls(events: &[ModelEvent]) -> Vec<(&str, &str, &Value)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCall { call_id, name, input } => Some((call_id.as_str(), name.as_str(), input)),
            _ => None,
        })
        .collect()
}

#[test]
fn anthropic_blocks_left_open_are_closed_when_the_message_ends() {
    let events = anthropic(&[
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "plan"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "call-1", "name": "read", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a\"}"}}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "call-2", "name": "write", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
        json!({"type": "message_stop"}),
    ]);
    assert!(events
        .iter()
        .any(|event| matches!(event, ModelEvent::NativeItemCaptured { item } if item.payload["signature"] == "sig")));
    let calls = tool_calls(&events);
    assert_eq!(calls[0], ("call-1", "read", &json!({"path": "a"})));
    assert_eq!((calls[1].0, calls[1].1), ("call-2", "write"));
    assert!(invalid_tool_arguments(calls[1].2).is_some(), "cut-off arguments are marked, not run");
    assert_eq!(calls.len(), 2);
    assert!(matches!(events.last(), Some(ModelEvent::Finished { finish_reason, .. }) if finish_reason == "tool_calls"));
}

/// A quote inside a string was not escaped, so the string is over. The endpoint lets only blanks through from there, and
/// the model writes them up to the output limit.
#[test]
fn a_call_whose_arguments_get_nowhere_is_cut_off() {
    let pieces = |blanks: usize| {
        let mut pieces = vec!["{\"code\":\"echo {\"".to_owned()];
        pieces.resize(1 + blanks, " \n".repeat(100));
        pieces
    };
    let responses = |blanks: usize| {
        let mut frames = vec![
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "a", "type": "function_call", "call_id": "call-1", "name": "run", "arguments": ""}}),
        ];
        frames.extend(pieces(blanks).iter().map(|piece| json!({"type": "response.function_call_arguments.delta", "item_id": "a", "output_index": 0, "delta": piece})));
        decode(ResponsesStreamDecoder::new(QuotaBucketId::new("test")), &frames)
    };
    let chat = |blanks: usize| {
        let call = |fragment: Value| json!({"choices": [{"index": 0, "delta": {"tool_calls": [fragment]}}]});
        let mut frames = vec![call(json!({"index": 0, "id": "call-1", "function": {"name": "run", "arguments": ""}}))];
        frames.extend(pieces(blanks).iter().map(|piece| call(json!({"index": 0, "function": {"arguments": piece}}))));
        decode(ChatCompletionsStreamDecoder::new(QuotaBucketId::new("test")), &frames)
    };
    let anthropic = |blanks: usize| {
        let mut frames = vec![
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "call-1", "name": "run", "input": {}}}),
        ];
        frames.extend(pieces(blanks).iter().map(|piece| json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": piece}})));
        decode(AnthropicStreamDecoder::new(QuotaBucketId::new("test")), &frames)
    };
    let endpoints: [&dyn Fn(usize) -> Result<Vec<ModelEvent>, ProviderError>; 3] = [&responses, &chat, &anthropic];
    for answer in endpoints {
        assert!(answer(9).is_err(), "it can still go on, so this is a stream that broke off");
        let events = answer(10).unwrap();
        let calls = tool_calls(&events);
        assert_eq!((calls.len(), calls[0].0, calls[0].1), (1, "call-1", "run"));
        assert!(invalid_tool_arguments(calls[0].2).is_some(), "the model is asked to send it again");
        assert!(matches!(events.last(), Some(ModelEvent::Finished { finish_reason, .. }) if finish_reason == "length"));
    }
}

#[test]
fn responses_calls_left_open_are_closed_when_the_response_ends() {
    let events = responses(&[
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "z", "type": "function_call", "call_id": "call-1", "name": "read", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "z", "output_index": 0, "delta": "{\"path\":\"a\"}"}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "a", "type": "function_call", "call_id": "call-2", "name": "write", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "a", "output_index": 1, "delta": "{\"path\":"}),
        json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
    ]);
    let calls = tool_calls(&events);
    assert_eq!(calls[0], ("call-1", "read", &json!({"path": "a"})));
    assert_eq!((calls[1].0, calls[1].1), ("call-2", "write"));
    assert!(invalid_tool_arguments(calls[1].2).is_some(), "cut-off arguments are marked, not run");
    assert_eq!(calls.len(), 2);
    assert!(matches!(events.last(), Some(ModelEvent::Finished { .. })));
}

#[test]
fn responses_calls_that_only_the_final_output_reports_are_emitted_once() {
    let call = |id: &str, call_id: &str, name: &str| json!({"id": id, "type": "function_call", "call_id": call_id, "name": name, "arguments": "{\"path\":\"a\"}"});
    // Nothing but the final event.
    let events = responses(&[json!({"type": "response.completed", "response": {"output": [
        {"type": "message", "content": []}, call("i1", "call-1", "read"), call("i2", "call-2", "write"),
    ]}})]);
    let input = json!({"path": "a"});
    assert_eq!(tool_calls(&events), [("call-1", "read", &input), ("call-2", "write", &input)]);

    // The first call was closed properly and the second one was only opened. The final output lists both; some servers
    // give the items new ids there.
    for (first, second) in [("call-1", "call-2"), ("new-1", "new-2")] {
        let events = responses(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": call("i1", "call-1", "read")}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": call("i1", "call-1", "read")}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "i2", "type": "function_call", "call_id": "call-2", "name": "write"}}),
            json!({"type": "response.completed", "response": {"output": [call("x", first, "read"), call("y", second, "write")]}}),
        ]);
        assert_eq!(tool_calls(&events), [("call-1", "read", &input), ("call-2", "write", &input)]);
    }
}

fn chat_call(call: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}}]})
}

fn chat_end() -> [Value; 2] {
    [json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}), json!("[DONE]")]
}

#[test]
fn chat_call_fragments_that_repeat_the_name_or_change_the_id_stay_one_call() {
    let input = json!({"path": "a"});
    for later_id in ["", "call-1", "random-2"] {
        let mut later = json!({"index": 0, "id": later_id, "function": {"name": "read", "arguments": "\"a\"}"}});
        if later_id == "random-2" {
            // A server that makes up an id for every fragment leaves the name out of the later ones.
            later["function"]["name"] = json!(null);
        }
        let [finish, done] = chat_end();
        let events = chat(&[
            chat_call(json!({"index": 0, "id": "call-1", "function": {"name": "read", "arguments": "{\"path\":"}})),
            chat_call(later),
            finish,
            done,
        ]);
        assert_eq!(tool_calls(&events), [("call-1", "read", &input)], "later id {later_id:?}");
    }
}

#[test]
fn chat_calls_without_an_index_or_with_the_same_one_stay_separate() {
    let (a, b) = (json!({"path": "a"}), json!({"path": "b"}));
    for index in [json!(null), json!(0)] {
        let [finish, done] = chat_end();
        let events = chat(&[
            chat_call(json!({"index": index, "id": "call-1", "function": {"name": "read", "arguments": "{\"path\":"}})),
            chat_call(json!({"index": index, "function": {"arguments": "\"a\"}"}})),
            chat_call(json!({"index": index, "id": "call-2", "function": {"name": "read", "arguments": "{\"path\":"}})),
            chat_call(json!({"index": index, "function": {"arguments": "\"b\"}"}})),
            finish,
            done,
        ]);
        assert_eq!(tool_calls(&events), [("call-1", "read", &a), ("call-2", "read", &b)], "index {index}");
    }
}

#[test]
fn chat_answers_are_complete_with_a_finish_reason_even_without_a_done_marker() {
    let call =
        chat_call(json!({"index": 0, "id": "call-1", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}}));
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 7}});
    let [finish, done] = chat_end();
    let marked = chat(&[call.clone(), finish.clone(), usage.clone(), done]);
    assert_eq!(tool_calls(&marked), [("call-1", "read", &json!({"path": "a"}))]);
    assert!(matches!(&marked[1..], [ModelEvent::Usage { usage }, ModelEvent::Finished { finish_reason, .. }]
        if usage.output_tokens == 7 && finish_reason == "tool_calls"));
    assert_eq!(chat(&[call.clone(), finish, usage]), marked);

    // Nothing says that the arguments are complete, so the call must not run.
    let broken_off = decode(ChatCompletionsStreamDecoder::new(QuotaBucketId::new("test")), &[call]);
    assert!(matches!(broken_off, Err(ProviderError::Protocol { .. })), "{broken_off:?}");
}

#[test]
fn chat_reads_reasoning_from_the_field_a_server_uses() {
    let delta = |delta: Value| json!({"choices": [{"index": 0, "delta": delta}]});
    let [finish, done] = chat_end();
    let events = chat(&[
        delta(json!({"reasoning": "a"})),
        delta(json!({"reasoning_content": "b", "reasoning": null})),
        delta(json!({"reasoning_content": "c", "reasoning": "c", "content": "d"})),
        finish,
        done,
    ]);
    let reasoning = |text: &str| ModelEvent::ReasoningDelta { text: text.into() };
    assert_eq!(
        events[..4],
        [reasoning("a"), reasoning("b"), reasoning("c"), ModelEvent::TextDelta { text: "d".into() }]
    );
}

#[test]
fn an_answer_ends_with_the_same_word_on_every_channel() {
    let anthropic_end = |reason: &str| {
        anthropic(&[
            json!({"type": "message_delta", "delta": {"stop_reason": reason}}),
            json!({"type": "message_stop"}),
        ])
    };
    let chat_end = |reason: &str| {
        chat(&[json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}), json!("[DONE]")])
    };
    let responses_end = |reason: &str| {
        responses(&[json!({
            "type": "response.incomplete",
            "response": {"status": "incomplete", "incomplete_details": {"reason": reason}},
        })])
    };
    let gemini_end = |reason: &str| {
        let content = json!({"role": "model", "parts": [{"text": "text"}]});
        gemini(&[json!({"candidates": [{"index": 0, "finishReason": reason, "content": content}]})])
    };
    let blocked_prompt = gemini(&[json!({"promptFeedback": {"blockReason": "OTHER"}})]);
    for (word, answers) in [
        ("stop", vec![anthropic_end("end_turn"), chat_end("stop"), gemini_end("STOP")]),
        ("tool_calls", vec![anthropic_end("tool_use"), chat_end("tool_calls")]),
        (
            "length",
            vec![
                anthropic_end("max_tokens"),
                chat_end("length"),
                gemini_end("MAX_TOKENS"),
                responses_end("max_output_tokens"),
                // Whatever the reason is, an incomplete answer is not a finished one.
                responses_end("a reason of tomorrow"),
            ],
        ),
        (
            "content_filter",
            vec![
                anthropic_end("refusal"),
                chat_end("content_filter"),
                responses_end("content_filter"),
                gemini_end("SAFETY"),
                gemini_end("PROHIBITED_CONTENT"),
                blocked_prompt,
            ],
        ),
        ("error", vec![chat_end("error"), gemini_end("OTHER")]),
    ] {
        for events in answers {
            let Some(ModelEvent::Finished { finish_reason, .. }) = events.last() else {
                panic!("no end in {events:?}")
            };
            assert_eq!(finish_reason, word, "{events:?}");
        }
    }
}
