use harness_types::{Block, Message, ModelEvent, NativeItem, Role};
use serde_json::json;

use super::input::convert_responses_messages;
use super::*;
use crate::stream::SseEventDecoder;
use crate::SseEvent;

#[tokio::test]
async fn only_openai_itself_is_charged_for_cache_writes() {
    use crate::conversation::request;
    use crate::fake_transport::{answer, FakeTransport};
    use crate::RequestProvider;

    let usage = json!({
        "input_tokens":12000,"output_tokens":100,
        "input_tokens_details":{
            "cached_tokens":4000, "cache_write_tokens":7000,
            "cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}
        },
        "output_tokens_details":{"reasoning_tokens":20}
    });
    let decode = async |base_url: &str, usage: Value| {
        let event = json!({"type":"response.completed","response":{"status":"completed","usage":usage}});
        let transport = FakeTransport::new([answer([format!("event: response.completed\ndata: {event}\n\n")])]);
        let config = ResponsesConfig {
            base_url: base_url.into(),
            api_key: Some("fixture-not-a-key".into()),
            ..Default::default()
        };
        let provider = ResponsesProvider::with_transport(config, transport);
        let mut request = request("openai", "gpt-5", vec![]);
        request.thinking = harness_types::ThinkingLevel::Low;
        let wire = provider.prepare(request).unwrap();
        let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            if let ModelEvent::Usage { usage } = event.unwrap() {
                return usage;
            }
        }
        panic!("no usage on completed response");
    };
    let official = "https://api.openai.com/v1";
    let u = decode(official, usage.clone()).await;
    assert_eq!(
        (u.input_tokens, u.cache_read_tokens, u.cache_write_tokens, u.total_input_tokens()),
        (1000, 4000, 7000, 12000)
    );
    assert_eq!((u.output_tokens, u.reasoning_tokens), (100, Some(20)));
    assert_eq!((u.cache_write_30m_tokens, u.cache_write_12h_tokens), (Some(3000), Some(4000)));
    assert_eq!((u.cache_write_5m_tokens, u.cache_write_1h_tokens), (None, None));
    assert!(u.cache_write_known);

    // Existing compatible gateways may emit look-alike fields; no new billing categorization.
    let relay = decode("https://relay.example/v1", usage.clone()).await;
    assert_eq!((relay.input_tokens, relay.cache_write_known, relay.cache_write_30m_tokens), (8000, false, None));

    let mut total_only = usage.clone();
    total_only["input_tokens_details"].as_object_mut().unwrap().remove("cache_write_tokens_details");
    let u = decode(official, total_only).await;
    assert!(u.cache_write_known);
    assert_eq!((u.input_tokens, u.cache_write_tokens, u.cache_write_30m_tokens), (1000, 7000, None));

    let mut wrong_split = usage.clone();
    wrong_split["input_tokens_details"]["cache_write_tokens_details"]["ttl_30m_tokens"] = json!(5000);
    let u = decode(official, wrong_split).await;
    assert!(u.cache_write_known);
    assert_eq!((u.input_tokens, u.cache_write_tokens, u.cache_write_12h_tokens), (1000, 7000, None));

    let mut impossible = usage.clone();
    impossible["input_tokens_details"]["cache_write_tokens"] = json!(9000);
    let u = decode(official, impossible).await;
    assert_eq!((u.input_tokens, u.cache_write_known, u.cache_write_30m_tokens), (8000, false, None));

    let mut absent = usage.clone();
    absent["input_tokens_details"] = json!({"cached_tokens":4000});
    let u = decode(official, absent.clone()).await;
    assert_eq!((u.input_tokens, u.cache_write_known, u.cache_write_12h_tokens), (8000, false, None));
    absent["input_tokens_details"]["cache_write_tokens"] = json!(0);
    absent["input_tokens_details"]["cache_write_tokens_details"] = json!({"ttl_30m_tokens":0,"ttl_12h_tokens":0});
    let u = decode(official, absent).await;
    assert_eq!((u.input_tokens, u.cache_write_known, u.cache_write_12h_tokens), (8000, true, Some(0)));
}

#[test]
fn reports_actual_service_tier_without_equating_it_to_requested_tier() {
    let mut decoder = ResponsesStreamDecoder::new("test".into());
    decoder.set_requested_service_tier(Some("priority".into()));
    for (event, tier) in [("response.created", "flex"), ("response.completed", "default")] {
        let output = decoder
            .on_sse_event(SseEvent {
                event: None,
                data: json!({"type":event,"response":{"service_tier":tier}}).to_string(),
                id: None,
                retry_ms: None,
            })
            .unwrap();
        assert!(matches!(&output[0], ModelEvent::NativeItemCaptured { item }
            if item.payload["service_tier"] == tier && item.payload["requested_service_tier"] == "priority"));
    }
}

#[test]
fn refusals_of_reasoning_items_are_recognised_by_what_they_name() {
    let refuses = |message: &str| refuses_reasoning(&ProviderError::Protocol { message: message.into() });
    for message in [
        "HTTP 400: The encrypted content for item rs_1 could not be verified. Reason: Encrypted content could not be \
         decrypted or parsed. (invalid_encrypted_content)",
        "Item 'rs_1' of type 'reasoning' was provided without its required following item.",
        "Item with id 'rs_1' not found. Items are not persisted when `store` is set to false.",
        "Unknown parameter: 'input[1].encrypted_content'.",
        "Invalid value: 'reasoning'. Supported values are: 'message' and 'function_call'. (input[1].type)",
    ] {
        assert!(refuses(message), "{message}");
    }
    for message in
        ["HTTP 400: Unsupported value: 'max' for 'reasoning.effort'", "HTTP 400: input[2].content is too long"]
    {
        assert!(!refuses(message), "{message}");
    }
}

#[test]
fn only_the_reasoning_items_are_taken_out() {
    let item = |kind: &str| json!({ "type": kind });
    let mut body = json!({ "input": [item("message"), item("reasoning"), item("function_call")] });
    assert!(remove_reasoning(&mut body));
    assert_eq!(body, json!({ "input": [item("message"), item("function_call")] }));
    assert!(!remove_reasoning(&mut body), "nothing is left to take out");
}

/// What the decoder makes of these events, up to the first error.
fn decode(events: &[Value]) -> Result<Vec<ModelEvent>, ProviderError> {
    let mut decoder = ResponsesStreamDecoder::new("test".into());
    let mut out = Vec::new();
    for event in events {
        let event = SseEvent { event: None, data: event.to_string(), id: None, retry_ms: None };
        out.extend(decoder.on_sse_event(event)?);
    }
    Ok(out)
}

/// The calls of an answer whose items are never closed.
fn calls(events: Value) -> Vec<(String, String, Value)> {
    let mut events = events.as_array().unwrap().clone();
    events.push(json!({"type": "response.completed", "response": {}}));
    let call = |event| match event {
        ModelEvent::ToolCall { call_id, name, input } => Some((call_id.as_str().to_owned(), name, input)),
        _ => None,
    };
    decode(&events).unwrap().into_iter().filter_map(call).collect()
}

#[test]
fn a_call_is_put_together_from_all_of_its_events() {
    let (added, delta, done) = (
        "response.output_item.added",
        "response.function_call_arguments.delta",
        "response.function_call_arguments.done",
    );
    // Only the item has an id. The complete arguments replace the pieces.
    let one = calls(json!([
        {"type": added, "output_index": 0, "item": {"type": "function_call", "id": "fc_1", "name": "f"}},
        {"type": delta, "item_id": "fc_1", "delta": "{\"lost"},
        {"type": done, "item_id": "fc_1", "arguments": "{\"a\":1}"},
    ]));
    assert_eq!(one, [("fc_1".to_owned(), "f".to_owned(), json!({"a": 1}))]);
    // Without any id the place in the output tells the calls apart.
    let two = calls(json!([
        {"type": added, "output_index": 0, "item": {"type": "function_call", "call_id": "x", "name": "f"}},
        {"type": added, "output_index": 1, "item": {"type": "function_call", "call_id": "y", "name": "g"}},
        {"type": delta, "output_index": 1, "delta": "{\"b\":2}"},
        {"type": delta, "output_index": 0, "delta": "{\"a\":1}"},
    ]));
    let named = |id: &str, name: &str, input| (id.to_owned(), name.to_owned(), input);
    assert_eq!(two, [named("x", "f", json!({"a": 1})), named("y", "g", json!({"b": 2}))]);
}

#[test]
fn a_program_runs_only_if_all_of_it_has_come() {
    const PROGRAM: &str = "await h.sh(\"ls\");\nreturn 1;";
    let item = |status: Value, input: &str| json!({"type": "custom_tool_call", "id": "ctc", "call_id": "c", "name": "run_code", "status": status, "input": input});
    let added =
        json!({"type": "response.output_item.added", "output_index": 0, "item": item(json!("in_progress"), "")});
    let delta = |text: &str| json!({"type": "response.custom_tool_call_input.delta", "item_id": "ctc", "output_index": 0, "delta": text});
    let done =
        |status: Value| json!({"type": "response.output_item.done", "output_index": 0, "item": item(status, PROGRAM)});
    let end = |how: &str, output: Value| json!({"type": format!("response.{how}"), "response": {"output": output}});
    let input = |what: &str, events: &[&Value]| {
        let events: Vec<Value> = events.iter().map(|event| (*event).clone()).collect();
        let is_call = |event: &ModelEvent| matches!(event, ModelEvent::ToolCall { .. });
        let mut calls: Vec<_> = decode(&events).unwrap().into_iter().filter(is_call).collect();
        let Some(ModelEvent::ToolCall { call_id, name, input }) = calls.pop() else { panic!("no call: {what}") };
        assert_eq!((calls.len(), call_id.as_str(), name.as_str()), (0, "c", "run_code"), "{what}");
        input
    };
    let (start, rest) = PROGRAM.split_at(12);
    let (start, rest, blanks) = (delta(start), delta(rest), delta(&"\n".repeat(2_000)));
    let all =
        json!({"type": "response.custom_tool_call_input.done", "item_id": "ctc", "output_index": 0, "input": PROGRAM});
    let (completed, incomplete) = (end("completed", json!([])), end("incomplete", json!([])));
    let [whole, cut, silent] = [json!("completed"), json!("incomplete"), json!(null)].map(done);
    let only_at_the_end = end("completed", json!([item(json!("completed"), PROGRAM)]));
    let cut_at_the_end = end("incomplete", json!([item(json!("incomplete"), PROGRAM)]));
    for (what, events) in [
        ("its item says so, and the answer was cut off later", &[&added, &start, &rest, &whole, &incomplete][..]),
        ("its item says nothing, but the answer is complete", &[&added, &start, &silent, &completed]),
        ("its item is never closed, but the answer is complete", &[&added, &start, &rest, &completed]),
        ("its text comes again as a whole", &[&added, &start, &all, &completed]),
        ("only the end has it", &[&only_at_the_end]),
    ] {
        assert_eq!(input(what, events), json!({"code": PROGRAM}), "{what}");
    }
    for (what, events) in [
        ("its item says so", &[&added, &start, &rest, &cut, &incomplete][..]),
        ("its item says nothing, and the answer was cut off", &[&added, &start, &silent, &incomplete]),
        ("its item is never closed", &[&added, &start, &incomplete]),
        ("the model got stuck", &[&added, &start, &blanks]),
        ("only the end has it", &[&cut_at_the_end]),
    ] {
        assert!(harness_types::invalid_tool_arguments(&input(what, events)).is_some(), "{what}");
    }
}

#[test]
fn a_provider_gets_the_phase_of_its_texts_back() {
    use crate::conversation::{message, request};

    let events = decode(&[json!({"type": "response.output_item.done", "item": {
        "type": "message", "role": "assistant", "phase": "commentary", "content": [{"type": "output_text", "text": "Look."}],
    }})]);
    let [ModelEvent::NativeItemCaptured { item: phase }] = &events.unwrap()[..] else { panic!("no phase") };
    let text = Block::Text { text: "Look.".into() };
    let call = Block::ToolUse { call_id: "c".into(), name: "f".into(), input: json!({}), rationale: None };
    let mut answer = message(Role::Assistant, vec![text, call]);
    answer.native_items.push(phase.clone());
    let input_for = |provider: &str, answer: &Message| {
        convert_responses_messages(&request(provider, "m", vec![answer.clone()]), true, false, None).unwrap()
    };
    let said = json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Look."}]});
    let mut with_phase = said.clone();
    with_phase["phase"] = json!("commentary");
    let call = json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"});
    let payload = json!({"provider_id": "one"});
    answer.native_items.push(NativeItem { backend: "chat".into(), kind: "request_backend".into(), payload });
    assert_eq!(input_for("one", &answer), [with_phase, call.clone()]);
    assert_eq!(input_for("another", &answer), [said, call]);
}

#[test]
fn an_answer_that_says_little_about_its_end() {
    let end = decode(&[json!({"type": "response.incomplete", "response": {"status": "incomplete"}})]).unwrap();
    let [ModelEvent::Finished { finish_reason, .. }] = &end[..] else { panic!("no usage was reported: {end:?}") };
    assert_eq!(finish_reason, harness_types::StopClass::Truncated.finish_reason(false));
    let error = decode(&[json!({"type": "error", "error": {"type": "strange_error", "message": "m"}})]).unwrap_err();
    assert!(error.to_string().contains("strange_error"), "{error}");
}

fn empty_responses_creation() -> Value {
    json!({"type":"response.created", "response":{
        "id":"resp_fixture", "status":"in_progress", "output":[], "error":null,
        "incomplete_details":null, "usage":null
    }})
}

#[test]
fn premature_responses_eof_is_retryable_only_for_confirmed_empty_lifecycle() {
    let created = empty_responses_creation();
    let feed = |decoder: &mut ResponsesStreamDecoder, value: Value| {
        decoder.on_sse_event(SseEvent { event: None, data: value.to_string(), id: None, retry_ms: None })
    };
    let mut decoder = ResponsesStreamDecoder::new("fixture".into());
    assert!(feed(&mut decoder, created.clone()).unwrap().is_empty());
    assert!(matches!(decoder.on_eof(), Err(ProviderError::Transport { retryable: true, .. })));

    for event in [
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"tool1","call_id":"c","name":"run_code"}}),
        json!({"type":"response.output_text.delta","delta":"reply"}),
        json!({"type":"response.reasoning_summary_text.delta","delta":"summary"}),
        json!({"type":"response.refusal.delta","delta":"refused"}),
        json!({"type":"response.mystery"}),
        json!({"type":"response.in_progress","response":{"id":"resp_other","status":"in_progress","output":[]}}),
    ] {
        let mut decoder = ResponsesStreamDecoder::new("fixture".into());
        feed(&mut decoder, created.clone()).unwrap();
        feed(&mut decoder, event).unwrap();
        assert!(matches!(decoder.on_eof(), Err(ProviderError::Protocol { .. })));
    }
    let mut decoder = ResponsesStreamDecoder::new("fixture".into());
    feed(&mut decoder, created.clone()).unwrap();
    decoder.on_sse_event(SseEvent { event: None, data: "[DONE]".into(), id: None, retry_ms: None }).unwrap();
    assert!(matches!(decoder.on_eof(), Err(ProviderError::Protocol { .. })));

    for event in [
        json!({"type":"response.created","response":{"id":"r","status":"in_progress","output":[{"type":"message"}]}}),
        json!({"type":"response.created","response":{"id":"r","status":"failed","output":[]}}),
        json!({"type":"response.created","response":{"id":"r","status":"in_progress"}}),
    ] {
        let mut decoder = ResponsesStreamDecoder::new("fixture".into());
        feed(&mut decoder, event).unwrap();
        assert!(matches!(decoder.on_eof(), Err(ProviderError::Protocol { .. })));
    }
}

#[tokio::test(start_paused = true)]
async fn responses_early_eof_retries_one_wire_request_without_replaying_output_or_rejections() {
    use crate::conversation::request;
    use crate::fake_transport::{answer, FakeTransport};
    use crate::RequestProvider;
    use harness_types::ThinkingLevel;
    let frame = |value: &Value| format!("data: {value}\n\n");
    let created = frame(&empty_responses_creation());
    let complete = frame(&json!({"type":"response.completed","response":{"status":"completed","output":[]}}));
    let tool = frame(
        &json!({"type":"response.output_item.added","item":{"type":"custom_tool_call","id":"t","name":"run_code","input":"partial"}}),
    );
    let text = frame(&json!({"type":"response.output_text.delta","delta":"already shown"}));
    let rejected = frame(
        &json!({"type":"response.failed","response":{"error":{"code":"invalid_request_error","message":"Request blocked."}}}),
    );
    for (name, bodies, effort, expected_requests, succeeds) in [
        ("recover", vec![created.clone(), complete.clone()], ThinkingLevel::Max, 2, true),
        ("bounded", vec![created.clone(), created.clone()], ThinkingLevel::Max, 2, false),
        ("partial text", vec![format!("{created}{text}")], ThinkingLevel::Max, 1, false),
        ("partial tool", vec![format!("{created}{tool}")], ThinkingLevel::Max, 1, false),
        ("explicit rejection", vec![format!("{created}{rejected}")], ThinkingLevel::Max, 1, false),
        ("persistent", vec![created.clone()], ThinkingLevel::Persistent, 1, false),
        ("persistent rejection", vec![format!("{created}{rejected}")], ThinkingLevel::Persistent, 1, false),
    ] {
        let transport = FakeTransport::new(bodies.into_iter().map(|s| answer([s])));
        let provider = ResponsesProvider::with_transport(
            ResponsesConfig {
                base_url: "https://relay.example/v1".into(),
                api_key: Some("fixture-not-a-key".into()),
                ..Default::default()
            },
            transport.clone(),
        );
        let mut req = request("relay", "gpt-6.3-astra", vec![]);
        req.thinking = effort;
        let wire = provider.prepare(req).unwrap();
        let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
        let (mut finished, mut failed, mut calls) = (false, false, 0);
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            match event {
                Ok(ModelEvent::Finished { .. }) => finished = true,
                Ok(ModelEvent::ToolCall { .. }) => calls += 1,
                Err(_) => {
                    failed = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!((finished, failed, calls), (succeeds, !succeeds, 0), "{name}");
        let requests = transport.requests();
        assert_eq!(requests.len(), expected_requests, "{name}");
        if requests.len() == 2 {
            assert_eq!(
                requests[0].body.text(),
                requests[1].body.text(),
                "only the exact current request may be retried"
            );
        }
    }
}

#[test]
fn blocked_error_keeps_safe_correlation_metadata_but_never_becomes_retryable() {
    let mut decoder = ResponsesStreamDecoder::new("fixture".into());
    let mut feed = |value: Value| {
        decoder.on_sse_event(SseEvent { event: None, data: value.to_string(), id: None, retry_ms: None })
    };
    feed(json!({"type":"response.created","response":{"id":"resp_abc123","status":"in_progress","output":[]}}))
        .unwrap();
    let err =
        feed(json!({"type":"error","sequence_number":7,"code":"invalid_request_error","message":"Request blocked.",
        "request_id":"req_abc123","param":"sensitive example","input":"private prompt"}))
        .unwrap_err();
    assert!(matches!(err, ProviderError::Protocol { ref message } if
        message.contains("response_id=resp_abc123") && message.contains("request_id=req_abc123")
        && message.contains("sequence=7") && message.contains("frames=2") && message.contains("invalid_request_error")
        && !message.contains("private prompt") && !message.contains("sensitive example")));
    let err = feed(json!({"type":"response.failed","response":{"id":"resp_encrypted_content","error":{
        "code":"server_error","message":"Request blocked.","request_id":"req_secret\nprivate"}}}))
    .unwrap_err();
    assert!(matches!(err, ProviderError::Protocol { ref message } if
        !message.contains("encrypted_content") && !message.contains("private")));
}
