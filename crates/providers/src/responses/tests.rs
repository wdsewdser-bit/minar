use harness_types::ModelEvent;
use serde_json::json;

use super::*;
use crate::stream::SseEventDecoder;
use crate::SseEvent;

#[tokio::test]
async fn native_responses_meters_reported_openai_writes_without_applying_them_to_relays() {
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use crate::{HttpTransport, RequestProvider};

    struct BytesOnce(Option<bytes::Bytes>);
    impl futures_core::Stream for BytesOnce {
        type Item = Result<bytes::Bytes, ProviderError>;
        fn poll_next(mut self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.take().map(Ok))
        }
    }
    struct Mock(Value);
    impl HttpTransport for Mock {
        fn post_sse(
            &self,
            _: HttpRequestSpec,
            _: CancellationToken,
        ) -> BoxFuture<Result<crate::HttpSseResponse, crate::HttpTransportError>> {
            let data = json!({ "type":"response.completed", "response":{"status":"completed","usage":self.0} });
            Box::pin(async move {
                Ok(crate::HttpSseResponse {
                    status: 200,
                    stream: Box::pin(BytesOnce(Some(bytes::Bytes::from(format!(
                        "event: response.completed\ndata: {data}\n\n"
                    ))))),
                })
            })
        }
    }

    let usage = json!({
        "input_tokens":12000,"output_tokens":100,
        "input_tokens_details":{
            "cached_tokens":4000, "cache_write_tokens":7000,
            "cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}
        },
        "output_tokens_details":{"reasoning_tokens":20}
    });
    let decode = async |base_url: &str, usage: Value| {
        let provider = ResponsesProvider::with_transport(
            ResponsesConfig {
                base_url: base_url.into(),
                api_key: Some("fixture-not-a-key".into()),
                ..Default::default()
            },
            Arc::new(Mock(usage)),
        );
        let wire = provider
            .prepare(PreparedRequest {
                session_id: "fixture".into(),
                run_id: "r".into(),
                step_id: "s".into(),
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                tier: harness_types::Tier::Low,
                thinking: harness_types::ThinkingLevel::Low,
                quota_bucket_id: "fixture".into(),
                system_layers: vec![],
                messages: vec![],
                tools_schema: json!([]),
                max_output_tokens: 100,
            })
            .unwrap();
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
fn an_answer_that_says_little_about_its_end() {
    let end = decode(&[json!({"type": "response.incomplete", "response": {"status": "incomplete"}})]).unwrap();
    let [ModelEvent::Finished { finish_reason, .. }] = &end[..] else { panic!("no usage was reported: {end:?}") };
    assert_eq!(finish_reason, harness_types::StopClass::Truncated.finish_reason(false));
    let error = decode(&[json!({"type": "error", "error": {"type": "strange_error", "message": "m"}})]).unwrap_err();
    assert!(error.to_string().contains("strange_error"), "{error}");
}
