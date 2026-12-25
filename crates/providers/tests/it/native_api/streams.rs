//! Reading answers: pieces, limits, cancellation, errors and new tries.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness_providers::{
    parse_retry_after_ms, sse_bytes_to_model_stream, sse_bytes_to_model_stream_with_idle_timeout, AnthropicConfig,
    AnthropicProvider, AnthropicStreamDecoder, ChatCompletionsConfig, ChatCompletionsProvider, HttpRequestSpec,
    HttpStatusFailure, HttpTimeoutConfig, HttpTransport, HttpTransportError, RequestBody, RequestProvider,
    ReqwestTransport, ResponsesConfig, ResponsesProvider, RetryPolicy, SseEventDecoder, SseParser,
};
use harness_types::{CallId, ModelEvent, ProviderError, QuotaBucketId};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::builders::{anthropic_test_config, base_prepared_request, openai_chat_test_config, responses_test_config};
use crate::support::fake_transport::FakeTransport;
use crate::support::recorded_streams::{chunks, collect_model_events, in_chunks, recorded, silence, silent};

#[tokio::test]
async fn transient_stream_rejections_retry_only_before_content() {
    let chunk = |bytes| in_chunks(bytes, 32);
    for partial in [false, true] {
        let mut data = String::new();
        if partial {
            data.push_str("data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"first\"}}\n\n");
        }
        data.push_str("data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n");
        let transport = FakeTransport::new([chunk(data.into_bytes()), chunk(recorded("anthropic_stream.sse"))]);
        let mut config = anthropic_test_config();
        config.retry_policy.initial_backoff_ms = 0;
        config.retry_policy.max_retries = 1;
        let provider = AnthropicProvider::with_transport(config, transport.clone());
        let wire = provider.prepare(base_prepared_request("anthropic", "claude-opus-5-5")).unwrap();
        let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
        assert_eq!(transport.requests().len(), if partial { 1 } else { 2 });
        if partial {
            // The turn drops the partial answer and sends the request again, but only for a retryable error.
            assert!(matches!(events.last(), Some(Err(ProviderError::Transport { retryable: true, .. }))), "{events:?}");
        } else {
            assert!(events.iter().all(Result::is_ok), "{events:?}");
        }
    }
    for code in ["server_error", "server_is_overloaded", "slow_down"] {
        let error =
            format!("data: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"{code}\"}}}}}}\n\n");
        let transport = FakeTransport::new([chunk(error.into_bytes()), chunk(recorded("responses_stream.sse"))]);
        let mut config = responses_test_config();
        config.retry_policy.initial_backoff_ms = 0;
        config.retry_policy.max_retries = 1;
        let provider = ResponsesProvider::with_transport(config, transport.clone());
        let wire = provider.prepare(base_prepared_request("openai", "gpt-6-sol")).unwrap();
        let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
        assert!(events.iter().all(Result::is_ok), "{code}");
        assert_eq!(transport.requests().len(), 2);
    }

    let error = "data: {\"error\":{\"code\":502,\"message\":\"upstream unavailable\"}}\n\n";
    let transport =
        FakeTransport::new([chunk(error.as_bytes().to_vec()), chunk(recorded("chat_completions_openai.sse"))]);
    let mut config = openai_chat_test_config();
    config.retry_policy.initial_backoff_ms = 0;
    config.retry_policy.max_retries = 1;
    let provider = ChatCompletionsProvider::with_transport(config, transport.clone());
    let wire = provider.prepare(base_prepared_request("openai", "gpt-6-sol")).unwrap();
    let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(transport.requests().len(), 2);
}

#[test]
fn refusal_streams_emit_each_part_once_and_keep_final_only_refusals() {
    use harness_providers::{
        chat_completions::ChatCompletionsStreamDecoder,
        responses::ResponsesStreamDecoder,
        stream::{SseEvent, SseEventDecoder},
    };
    fn collect(decoder: &mut impl SseEventDecoder, frames: &[Value]) -> String {
        frames
            .iter()
            .flat_map(|v| {
                decoder.on_sse_event(SseEvent { event: None, data: v.to_string(), id: None, retry_ms: None }).unwrap()
            })
            .filter_map(|e| match e {
                ModelEvent::TextDelta { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .concat()
    }
    let bucket = QuotaBucketId::new("fixture");
    let item =
        json!({"type":"message","content":[{"type":"refusal","refusal":"not today"},{"type":"refusal","refusal":"!"}]});
    let response_frames = [
        json!({"type":"response.refusal.delta","output_index":0,"content_index":0,"delta":"not "}),
        json!({"type":"response.refusal.done","output_index":0,"content_index":0,"refusal":"not today"}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"output":[item]}}),
    ];
    assert_eq!(collect(&mut ResponsesStreamDecoder::new(bucket.clone()), &response_frames), "not today!");
    assert_eq!(collect(&mut ResponsesStreamDecoder::new(bucket.clone()), &response_frames[3..]), "not today!");
    let chat_frames = [
        json!({"choices":[{"index":0,"delta":{"refusal":"not "}}]}),
        json!({"choices":[{"index":0,"delta":{"refusal":"today"}}]}),
        json!({"choices":[{"index":0,"message":{"refusal":"not today"},"finish_reason":"stop"}]}),
    ];
    assert_eq!(collect(&mut ChatCompletionsStreamDecoder::new(bucket.clone()), &chat_frames), "not today");
    assert_eq!(collect(&mut ChatCompletionsStreamDecoder::new(bucket), &chat_frames[2..]), "not today");
}

#[tokio::test]
async fn quota_bucket_roundtrip_and_anthropic_5m_1h_breakdown() {
    // A quota_bucket_id of the request survives prepare, start and the usage event
    let prov = AnthropicProvider::with_transport(
        anthropic_test_config(),
        FakeTransport::new([in_chunks(recorded("anthropic_stream.sse"), 64)]),
    );
    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    req.quota_bucket_id = QuotaBucketId::new("anthropic:enterprise_pool");
    let wire = prov.prepare(req).unwrap();

    let st = prov.start(wire, CancellationToken::new()).await.unwrap();
    let events: Vec<ModelEvent> = collect_model_events(st).await.into_iter().map(Result::unwrap).collect();
    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.quota_bucket_id, Some(QuotaBucketId::new("anthropic:enterprise_pool")));

    // Anthropic reports 5m and 1h cache writes, and cache_write_known = true
    let mut dec = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_creation_input_tokens\":300,\"cache_read_input_tokens\":100,\"cache_creation\":{\"ephemeral_5m_input_tokens\":120,\"ephemeral_1h_input_tokens\":180}}}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":25}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    for ev in parser.push_bytes(sse.as_bytes()).unwrap() {
        out.extend(dec.on_sse_event(ev).unwrap());
    }
    let u3 = out
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert!(u3.cache_write_known);
    assert_eq!(u3.cache_write_tokens, 300);
    assert_eq!(u3.cache_write_5m_tokens, Some(120));
    assert_eq!(u3.cache_write_1h_tokens, Some(180));
}

#[test]
fn sse_split_multibyte_utf8_and_cross_chunk_json_reassembly() {
    let mut raw = vec![0xEF, 0xBB, 0xBF];
    raw.extend_from_slice(&recorded("anthropic_stream.sse"));

    let mut parser = SseParser::new();
    let mut decoder = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    let mut decoded = Vec::new();

    for byte in raw {
        let sse_events = parser.push_bytes(&[byte]).expect("valid split utf8");
        for ev in sse_events {
            decoded.extend(decoder.on_sse_event(ev).expect("valid json"));
        }
    }
    for ev in parser.finish().expect("finish") {
        decoded.extend(decoder.on_sse_event(ev).expect("valid"));
    }
    assert!(decoded.contains(&ModelEvent::TextDelta { text: "中文测试 🚀 café".to_owned() }));
    assert!(decoded.contains(&ModelEvent::ToolCall {
        call_id: CallId::new("toolu_01"),
        name: "run_code".to_owned(),
        input: json!({ "code": "console.log(42)" }),
    }));
}

#[tokio::test]
async fn cancel_wakes_idle_pending_stream_immediately() {
    let prov = AnthropicProvider::with_transport(anthropic_test_config(), FakeTransport::new([silent()]));
    let wire = prov.prepare(base_prepared_request("anthropic", "claude-opus-5-5")).unwrap();
    let cancel = CancellationToken::new();
    let stream = prov.start(wire, cancel.clone()).await.unwrap();

    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancel_trigger.cancel();
    });

    let events = tokio::time::timeout(Duration::from_millis(500), collect_model_events(stream))
        .await
        .expect("cancelled pending stream must wake up immediately");
    assert_eq!(events, vec![Err(ProviderError::Cancelled)]);
}

#[tokio::test]
async fn cut_off_tool_arguments_in_a_finished_stream_become_a_marked_call() {
    let responses = concat!(
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"write\",\"arguments\":\"{\\\"p\\\":\"}}\n\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"
    );
    let chat = concat!(
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"p\\\":\"}}]},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let quota = || QuotaBucketId::new("openai:api");
    let events = [
        collect_model_events(sse_bytes_to_model_stream(
            chunks(responses.as_bytes().to_vec(), 8),
            harness_providers::ResponsesStreamDecoder::new(quota()),
            CancellationToken::new(),
        ))
        .await,
        collect_model_events(sse_bytes_to_model_stream(
            chunks(chat.as_bytes().to_vec(), 8),
            harness_providers::ChatCompletionsStreamDecoder::new(quota()),
            CancellationToken::new(),
        ))
        .await,
    ];
    for events in events {
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert!(
            events.iter().any(|e| matches!(e, Ok(ModelEvent::ToolCall { input, .. })
            if harness_types::invalid_tool_arguments(input).is_some())),
            "{events:?}"
        );
    }
}

#[tokio::test]
async fn premature_eof_errors_and_drops_unconfirmed_tool_calls_across_adapters() {
    // 1. Anthropic: an open tool_use without message_stop is a protocol error and gives no tool call
    let ant_incomplete = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_part\",\"name\":\"write\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":1\"}}\n\n"
    );
    let ant_ev = collect_model_events(sse_bytes_to_model_stream(
        chunks(ant_incomplete.as_bytes().to_vec(), 8),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(!ant_ev.iter().any(|r| matches!(r, Ok(ModelEvent::ToolCall { .. }))));
    assert!(matches!(ant_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    // 2. Responses: a function_call without response.completed is a protocol error and gives no tool call
    let rsp_incomplete = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"p\\\":\"}\n\n"
    );
    let rsp_ev = collect_model_events(sse_bytes_to_model_stream(
        chunks(rsp_incomplete.as_bytes().to_vec(), 8),
        harness_providers::ResponsesStreamDecoder::new(QuotaBucketId::new("openai:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(!rsp_ev.iter().any(|r| matches!(r, Ok(ModelEvent::ToolCall { .. }))));
    assert!(matches!(rsp_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    // 3. Chat Completions: tool_calls without an end are a protocol error and give no tool call
    let cc_incomplete = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_x\",\"function\":{\"name\":\"grep\",\"arguments\":\"{\\\"q\\\":\"}}]},\"finish_reason\":null}]}\n\n";
    let cc_ev = collect_model_events(sse_bytes_to_model_stream(
        chunks(cc_incomplete.as_bytes().to_vec(), 8),
        harness_providers::ChatCompletionsStreamDecoder::new(QuotaBucketId::new("openai:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(!cc_ev.iter().any(|r| matches!(r, Ok(ModelEvent::ToolCall { .. }))));
    assert!(matches!(cc_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    // 4. edge_unclosed_and_unknown.sse has no message_stop: a protocol error;
    //    after a message_stop, unknown events and half a UTF-8 character are ignored
    let raw_unclosed = recorded("edge_unclosed_and_unknown.sse");
    let unclosed_ev = collect_model_events(sse_bytes_to_model_stream(
        chunks(raw_unclosed, 3),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(matches!(unclosed_ev.first(), Some(Ok(ModelEvent::TextDelta { text })) if text == "已完整事件"));
    assert!(matches!(unclosed_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    let mut closed_with_trailing = b"unknown_field: ignored\n\nevent: future_unknown_event\ndata: {\"type\":\"future_unknown_event\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\ndata: trailing".to_vec();
    closed_with_trailing.extend_from_slice(&[0xE4, 0xB8]);
    let ok_ev: Vec<ModelEvent> = collect_model_events(sse_bytes_to_model_stream(
        chunks(closed_with_trailing, 3),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    ))
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert_eq!(
        ok_ev,
        vec![
            ModelEvent::TextDelta { text: "ok".to_owned() },
            ModelEvent::Finished { finish_reason: "stop".to_owned(), native_finish_reason: None },
        ]
    );
}

#[test]
fn debug_redacts_api_keys_and_auth_headers() {
    let secret = "sk-ant-super-secret-value-999";
    let mut a_cfg = AnthropicConfig::default();
    a_cfg.api_key = Some(secret.to_owned());
    let a_dbg = format!("{a_cfg:?}");
    assert!(!a_dbg.contains(secret));
    assert!(a_dbg.contains("[REDACTED]"));

    let mut r_cfg = ResponsesConfig::default();
    r_cfg.api_key = Some(secret.to_owned());
    let r_dbg = format!("{r_cfg:?}");
    assert!(!r_dbg.contains(secret));
    assert!(r_dbg.contains("[REDACTED]"));

    let mut c_cfg = ChatCompletionsConfig::openai();
    c_cfg.api_key = Some(secret.to_owned());
    let c_dbg = format!("{c_cfg:?}");
    assert!(!c_dbg.contains(secret));
    assert!(c_dbg.contains("[REDACTED]"));

    let spec = HttpRequestSpec {
        url: "https://example.invalid/v1/messages".to_owned(),
        headers: vec![
            ("authorization".to_owned(), format!("Bearer {secret}")),
            ("x-api-key".to_owned(), secret.to_owned()),
            ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
        ],
        body: RequestBody::new(&json!({})),
    };
    let spec_dbg = format!("{spec:?}");
    assert!(!spec_dbg.contains(secret));
    assert!(spec_dbg.contains("[REDACTED]"));
    assert!(spec_dbg.contains("2023-06-01"));
}

#[tokio::test(start_paused = true)]
async fn configurable_stream_idle_timeout_triggers_retryable_transport_error() {
    let stream = sse_bytes_to_model_stream_with_idle_timeout(
        silence(),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
        Duration::from_millis(50),
    );
    let handle = tokio::spawn(async move { collect_model_events(stream).await });
    tokio::time::advance(Duration::from_millis(60)).await;
    let events = handle.await.unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0], Err(ProviderError::Transport { retryable: true, .. })));
}

#[tokio::test]
async fn a_response_without_sse_events_is_an_error_that_quotes_the_body_without_credentials() {
    let start = |provider: &dyn RequestProvider, id: &str, model: &str| {
        provider.start(provider.prepare(base_prepared_request(id, model)).unwrap(), CancellationToken::new())
    };
    let key = "sk-test-key-that-must-not-leak";
    for body in [recorded("edge_empty.sse"), format!("{{\"error\":\"key {key} is not known here\"}}").into_bytes()] {
        let transport = || FakeTransport::new([in_chunks(body.clone(), 8)]);
        let mut anthropic = anthropic_test_config();
        let mut responses = responses_test_config();
        let mut chat = openai_chat_test_config();
        for (api_key, retry) in [
            (&mut anthropic.api_key, &mut anthropic.retry_policy),
            (&mut responses.api_key, &mut responses.retry_policy),
            (&mut chat.api_key, &mut chat.retry_policy),
        ] {
            *api_key = Some(key.to_owned());
            retry.max_retries = 0;
        }
        let streams = [
            start(&AnthropicProvider::with_transport(anthropic, transport()), "anthropic", "claude-opus-5-5").await,
            start(&ResponsesProvider::with_transport(responses, transport()), "openai", "gpt-6-sol").await,
            start(&ChatCompletionsProvider::with_transport(chat, transport()), "openai", "gpt-6-sol").await,
        ];
        for stream in streams {
            let events = collect_model_events(stream.unwrap()).await;
            let [Err(ProviderError::Transport { message, retryable: true })] = events.as_slice() else {
                panic!("{events:?}")
            };
            assert!(!message.contains(key), "{message}");
            assert_eq!(message.contains("is not known here"), !body.is_empty(), "{message}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn retry_429_with_and_without_retry_after_and_529_backoff() {
    let ok_sse = recorded("anthropic_stream.sse");
    let cfg = anthropic_test_config();

    let transport_ra = FakeTransport::new([
        Err(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: Some(5_000),
            body: "rate limit".to_owned(),
        })),
        in_chunks(ok_sse.clone(), 64),
    ]);
    let mut retry_cfg = cfg.clone();
    retry_cfg.retry_policy =
        RetryPolicy { max_retries: 2, initial_backoff_ms: 500, max_backoff_ms: 30_000, multiplier: 2.0 };
    let provider_ra = AnthropicProvider::with_transport(retry_cfg.clone(), transport_ra.clone());
    let wire = provider_ra.prepare(base_prepared_request("anthropic", "claude-opus-5-5")).unwrap();

    let t0 = tokio::time::Instant::now();
    let stream =
        provider_ra.start(wire.clone(), CancellationToken::new()).await.expect("retry with retry-after succeeds");
    assert!(t0.elapsed() >= Duration::from_millis(5_000));
    assert_eq!(transport_ra.requests().len(), 2);
    assert!(!collect_model_events(stream).await.is_empty());

    let transport_no_ra = FakeTransport::new([
        Err(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: None,
            body: "slow down".to_owned(),
        })),
        Err(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: None,
            body: "slow down again".to_owned(),
        })),
        in_chunks(ok_sse, 64),
    ]);
    let provider_no_ra = AnthropicProvider::with_transport(retry_cfg.clone(), transport_no_ra.clone());
    let t1 = tokio::time::Instant::now();
    let _ = provider_no_ra
        .start(wire.clone(), CancellationToken::new())
        .await
        .expect("429 backoff succeeds on 3rd attempt");
    let elapsed_no_ra = t1.elapsed();
    assert!(elapsed_no_ra >= Duration::from_millis(1_500) && elapsed_no_ra < Duration::from_millis(2_500));
    assert_eq!(transport_no_ra.requests().len(), 3);

    let transport_529 = FakeTransport::new([
        Err(HttpTransportError::Status(HttpStatusFailure {
            status: 529,
            retry_after_ms: None,
            body: "overloaded".to_owned(),
        })),
        Err(HttpTransportError::Status(HttpStatusFailure {
            status: 529,
            retry_after_ms: None,
            body: "still overloaded".to_owned(),
        })),
        Err(HttpTransportError::Status(HttpStatusFailure {
            status: 529,
            retry_after_ms: None,
            body: "exhausted".to_owned(),
        })),
    ]);
    let provider_529 = AnthropicProvider::with_transport(retry_cfg.clone(), transport_529.clone());
    let err_529 = match provider_529.start(wire.clone(), CancellationToken::new()).await {
        Ok(_) => panic!("expected Transport error"),
        Err(err) => err,
    };
    assert_eq!(transport_529.requests().len(), 3);
    assert!(matches!(err_529, ProviderError::Transport { retryable: true, .. }));

    let transport_401 = FakeTransport::new([Err(HttpTransportError::Status(HttpStatusFailure {
        status: 401,
        retry_after_ms: None,
        body: "invalid key".to_owned(),
    }))]);
    let provider_401 = AnthropicProvider::with_transport(retry_cfg, transport_401.clone());
    let err_401 = match provider_401.start(wire, CancellationToken::new()).await {
        Ok(_) => panic!("expected AuthRequired"),
        Err(err) => err,
    };
    assert_eq!(transport_401.requests().len(), 1);
    assert!(matches!(err_401, ProviderError::AuthRequired { .. }));

    let now = UNIX_EPOCH + Duration::from_secs(1_794_764_700);
    assert_eq!(parse_retry_after_ms(Some("3.5"), None, now), Some(3_500));
    assert_eq!(parse_retry_after_ms(Some("10"), Some("1250"), now), Some(1_250));
    assert_eq!(parse_retry_after_ms(Some("Sun, 15 Nov 2026 17:45:07 GMT"), None, now), Some(7_000));
    let _ = SystemTime::now();
}

#[tokio::test]
async fn cancel_during_retry_backoff_returns_cancelled_immediately() {
    let transport = FakeTransport::new([Err(HttpTransportError::Status(HttpStatusFailure {
        status: 429,
        retry_after_ms: Some(60_000),
        body: "long wait".to_owned(),
    }))]);
    let mut cfg = anthropic_test_config();
    cfg.cache_ttl_secs = 900;
    cfg.http_timeouts =
        HttpTimeoutConfig { connect_timeout: Duration::from_secs(5), stream_idle_timeout: Duration::from_secs(15) };
    let provider = AnthropicProvider::with_transport(cfg, transport);
    assert_eq!(provider.capabilities().cache_ttl_secs, 900);
    assert!(!provider.capabilities().lossless_thinking_switch);

    let wire = provider.prepare(base_prepared_request("anthropic", "claude-opus-5-5")).unwrap();
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel_clone.cancel();
    });
    let err = match provider.start(wire, cancel).await {
        Ok(_) => panic!("expected Cancelled"),
        Err(err) => err,
    };
    assert_eq!(err, ProviderError::Cancelled);
}

/// A peer that accepts the connection and then stops answering must not hold a request forever:
/// neither before the headers nor in the middle of an error body.
#[tokio::test]
async fn transport_gives_up_on_missing_headers_and_on_a_stalled_error_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        // The first peer reads the request and never answers.
        let (mut silent, _) = listener.accept().await.unwrap();
        let _ = silent.read(&mut buf).await;
        // The second sends a status, then a body that stops short of its declared length.
        let (mut stalled, _) = listener.accept().await.unwrap();
        let _ = stalled.read(&mut buf).await;
        stalled
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 100\r\nretry-after: 7\r\n\r\npartial")
            .await
            .unwrap();
        stalled.flush().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop((silent, stalled));
    });
    let transport =
        ReqwestTransport::new().with_response_timeouts(Duration::from_millis(200), Duration::from_millis(200));
    let spec = || HttpRequestSpec {
        url: format!("http://{addr}/v1/messages"),
        headers: Vec::new(),
        body: RequestBody::new(&json!({})),
    };
    let started = std::time::Instant::now();

    let silent = transport.post_sse(spec(), CancellationToken::new()).await;
    let Err(HttpTransportError::Transport { message, retryable }) = silent else {
        panic!("a peer that never sends headers is a transport error");
    };
    assert!(retryable && message.contains("no response headers"), "{message}");

    let stalled = transport.post_sse(spec(), CancellationToken::new()).await;
    let Err(HttpTransportError::Status(failure)) = stalled else {
        panic!("a stalled error body is still reported as its status");
    };
    assert_eq!((failure.status, failure.retry_after_ms), (503, Some(7000)));
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    server.abort();
}

/// A long line that arrives in small pieces is parsed the same as when it arrives whole, with
/// further lines in the same push and CRLF endings still recognised.
#[test]
fn long_line_in_small_pieces_parses_like_one_push() {
    let long = "x".repeat(200_000);
    let wire = format!("event: big\r\ndata: {long}\r\n\r\ndata: tail-1\ndata: tail-2\n\nevent: last\ndata: z\n\n");
    let whole = SseParser::new().push_bytes(wire.as_bytes()).unwrap();
    assert_eq!(whole.len(), 3);
    assert_eq!(whole[0].data.len(), 200_000);
    assert_eq!(whole[1].data, "tail-1\ntail-2");
    for size in [1usize, 7, 4096] {
        let mut parser = SseParser::new();
        let mut pieces = Vec::new();
        for chunk in wire.as_bytes().chunks(size) {
            pieces.extend(parser.push_bytes(chunk).unwrap());
        }
        assert_eq!(pieces, whole, "chunk size {size}");
        assert_eq!(parser.push_bytes(b"data: next\n\n").unwrap()[0].data, "next", "nothing was left over");
    }
}
