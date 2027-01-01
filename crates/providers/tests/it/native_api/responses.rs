//! The Responses API.

use std::sync::Arc;

use harness_providers::{
    sse_bytes_to_model_stream, CapabilityTable, ChatCompletionsProvider, HttpStatusFailure, HttpTransportError,
    RequestProvider, ResponsesConfig, ResponsesProvider,
};
use harness_types::{
    Block, CallId, ModelEvent, Provenance, ProviderError, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::builders::{
    base_prepared_request, openai_chat_test_config, reasoning_step, responses_test_config, sample_message, tool_result,
    user_text, DUMMY_TEST_KEY,
};
use crate::support::fake_transport::FakeTransport;
use crate::support::recorded_streams::{chunks, collect_model_events, in_chunks, recorded};

#[test]
fn responses_payload_carries_stable_hashed_session_prompt_cache_key() {
    let p = ResponsesProvider::new(ResponsesConfig::default());
    let mut a = base_prepared_request("2438", "gpt-6.3-astra");
    let k1 = p.build_payload(&a).unwrap()["prompt_cache_key"].as_str().unwrap().to_owned();
    a.run_id = RunId::new("run_other");
    a.step_id = StepId::new("step_other");
    assert_eq!(p.build_payload(&a).unwrap()["prompt_cache_key"], k1.as_str());
    assert!(!k1.contains("sess_w07"));
    let mut b = base_prepared_request("2438", "gpt-6.3-astra");
    b.session_id = SessionId::new("sess_other");
    assert_ne!(p.build_payload(&b).unwrap()["prompt_cache_key"], k1.as_str());
    // A subagent reads the prefix its parent wrote.
    let mut child = a.clone();
    child.session_id = format!("{}-subagent-abc", a.session_id).into();
    assert_eq!(p.build_payload(&child).unwrap()["prompt_cache_key"], k1.as_str());
    let c = base_prepared_request("chatgpt", "gpt-6.3-astra");
    assert!(p.build_payload(&c).unwrap().get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn explicit_astra_persistent_uses_responses_effort_without_subscription_wire() {
    let sse = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_test\",\"status\":\"completed\"}}\n\n"
    );
    let transport = FakeTransport::new([in_chunks(sse.as_bytes().to_vec(), 15)]);
    let provider = ResponsesProvider::with_transport(responses_test_config(), transport.clone());
    let mut req = base_prepared_request("relay", "gpt-6.3-astra");
    req.thinking = ThinkingLevel::Persistent;
    let wire = provider.prepare(req.clone()).unwrap();
    assert_eq!(wire.payload["model"], "gpt-6.3-astra");
    assert_eq!(wire.payload["reasoning"]["effort"], "persistent");
    assert!(wire.payload["reasoning"].get("context").is_none());
    assert!(wire.payload.get("max_output_tokens").is_some());
    let stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    assert!(collect_model_events(stream)
        .await
        .into_iter()
        .any(|e| { matches!(e, Ok(ModelEvent::TextDelta { text }) if text == "ok") }));
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body.json()["reasoning"]["effort"], "persistent");
    let mut other = req.clone();
    other.model_id = "gpt-6.2-astra".into();
    assert!(provider.prepare(other).is_err());
    req.quota_bucket_id = QuotaBucketId::new("prefetch");
    assert!(provider.prepare(req).is_err());
}

/// The id of every reasoning item and tool call of a Responses request, in order.
fn reasoning_and_calls(payload: &Value) -> Vec<&str> {
    let items = payload["input"].as_array().unwrap().iter();
    items
        .filter_map(|item| (if item["type"] == "reasoning" { &item["id"] } else { &item["call_id"] }).as_str())
        .collect()
}

#[test]
fn responses_sends_back_the_encrypted_reasoning_of_the_running_turn() {
    let mut req = base_prepared_request("openai", "gpt-6-sol");
    // Sandwich/actor may append a synthetic User message during a tool loop.
    let mut synthetic = user_text(9);
    synthetic.source = Provenance::CoreSynthetic;
    req.messages = vec![
        user_text(1),
        reasoning_step(2, "openai"),
        tool_result(3, Role::Tool),
        user_text(4),
        reasoning_step(5, "openai"),
        tool_result(6, Role::User),
        reasoning_step(7, "openai"),
        tool_result(8, Role::User),
        synthetic,
    ];
    let provider = ResponsesProvider::new(responses_test_config());
    assert!(!provider.capabilities().can_strip_thinking_mid_tool_loop, "the context keeps it, too");
    let payload = provider.build_payload(&req).unwrap();
    assert_eq!(
        reasoning_and_calls(&payload),
        ["call-2", "call-2", "rs_5", "call-5", "call-5", "rs_7", "call-7", "call-7"]
    );
    let items = payload["input"].as_array().unwrap();
    assert_eq!(items[4], json!({"type": "reasoning", "id": "rs_5", "encrypted_content": "enc-5"}));
    let rationales: Vec<_> = items
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| serde_json::from_str::<Value>(item["arguments"].as_str().unwrap()).unwrap()["rationale"].clone())
        .collect();
    assert_eq!(rationales, ["tool rationale 2", "tool rationale 5", "tool rationale 7"]);
}

#[test]
fn responses_leaves_out_reasoning_that_the_endpoint_would_refuse() {
    let mut elsewhere = reasoning_step(3, "another-provider");
    elsewhere.native_items[1].payload["id"] = json!("rs_of_another_provider");
    let mut plain = reasoning_step(5, "openai");
    plain.native_items[1].payload = json!({"id": "rs_without_encrypted_content", "summary": []});
    let mut unanswered = reasoning_step(7, "openai");
    unanswered.blocks = vec![Block::Reasoning { text: "broken off".into(), signature: None }];
    let mut req = base_prepared_request("openai", "gpt-6-sol");
    req.messages = vec![
        user_text(1),
        elsewhere,
        tool_result(4, Role::Tool),
        plain,
        tool_result(6, Role::Tool),
        unanswered,
        reasoning_step(8, "openai"),
        tool_result(9, Role::Tool),
    ];
    let payload = ResponsesProvider::new(responses_test_config()).build_payload(&req).unwrap();
    assert_eq!(reasoning_and_calls(&payload), ["call-3", "call-3", "call-5", "call-5", "rs_8", "call-8", "call-8"]);
}

#[tokio::test]
async fn responses_answers_although_the_endpoint_cannot_read_the_reasoning() {
    use harness_providers::keeper_http::{
        with_native_stream_context, HttpStreamHub, NativeStreamContext, NativeStreamTracker,
    };
    let unreadable = r#"{"error":{"message":"The encrypted content for item rs_2 could not be verified.","type":"invalid_request_error","code":"invalid_encrypted_content"}}"#;
    let answer = "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"answer\"}\n\n\
                  data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\"}}\n\n";
    let mut req = base_prepared_request("openai", "gpt-6-sol");
    req.messages = vec![user_text(1), reasoning_step(2, "openai"), tool_result(3, Role::Tool)];
    for through_keeper in [false, true] {
        let refusal = HttpStatusFailure { status: 400, retry_after_ms: None, body: unreadable.into() };
        let transport = FakeTransport::new([Err(HttpTransportError::Status(refusal)), in_chunks(answer, 64)]);
        let provider = ResponsesProvider::with_transport(responses_test_config(), transport.clone());
        let started = provider.start(provider.prepare(req.clone()).unwrap(), CancellationToken::new());
        let stream = if through_keeper {
            let keeper = NativeStreamContext {
                session_id: "session".into(),
                run_id: "run".into(),
                client: Arc::new(HttpStreamHub::with_transport(transport.clone())),
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            };
            with_native_stream_context(keeper, started).await
        } else {
            started.await
        };

        let events = collect_model_events(stream.unwrap()).await;
        assert_eq!(events.first(), Some(&Ok(ModelEvent::TextDelta { text: "answer".into() })), "{through_keeper}");
        assert!(events.iter().all(Result::is_ok), "{through_keeper}: {events:?}");
        let bodies: Vec<_> = transport.requests().iter().map(|request| request.body.json()).collect();
        let sent: Vec<_> = bodies.iter().map(reasoning_and_calls).collect();
        assert_eq!(sent, [vec!["rs_2", "call-2", "call-2"], vec!["call-2", "call-2"]], "{through_keeper}");
        let next = provider.prepare(req.clone()).unwrap();
        assert_eq!(reasoning_and_calls(&next.payload), ["call-2", "call-2"], "{through_keeper}: remembered");
    }
}

#[tokio::test]
async fn responses_reasoning_summary_parts_are_separated() {
    let sse = concat!(
        "event: response.reasoning_summary_part.added
",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"summary_index\":0}

",
        "event: response.reasoning_summary_text.delta
",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"**A**\"}

",
        "event: response.reasoning_summary_part.added
",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"summary_index\":1}

",
        "event: response.reasoning_summary_text.delta
",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"**B**\"}

",
        "event: response.completed
",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_02\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

"
    );
    let transport = FakeTransport::new([in_chunks(sse.as_bytes().to_vec(), 7)]);
    let provider = ResponsesProvider::with_transport(responses_test_config(), transport);
    let wire = provider.prepare(base_prepared_request("openai", "gpt-6-sol")).expect("prepare");
    let events: Vec<ModelEvent> = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            ModelEvent::ReasoningDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text,
        "**A**

**B**"
    );
}

#[tokio::test]
async fn responses_stream_capture_replay_and_validation() {
    // A recorded stream with a native reasoning item (summary and encrypted_content)
    let sse = concat!(
        "event: response.reasoning_summary_text.delta\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Plan: inspect.\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_01\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Plan: inspect.\"}],\"encrypted_content\":\"enc_blob_123\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"🔍\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_01\",\"status\":\"completed\",\"usage\":{\"input_tokens\":2500,\"input_tokens_details\":{\"cached_tokens\":2000},\"output_tokens\":120,\"output_tokens_details\":{\"reasoning_tokens\":45}}}}\n\n"
    );
    let transport = FakeTransport::new([in_chunks(sse.as_bytes().to_vec(), 7)]);
    let provider = ResponsesProvider::with_transport(responses_test_config(), transport);

    let req = base_prepared_request("openai", "gpt-6-sol");
    let wire = provider.prepare(req.clone()).expect("prepare responses");
    assert_eq!(wire.payload["reasoning"]["effort"], "high");
    assert_eq!(wire.payload["reasoning"]["summary"], "auto");
    assert_eq!(wire.payload["include"], json!(["reasoning.encrypted_content"]));

    let events: Vec<ModelEvent> = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

    let captured = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::NativeItemCaptured { item } => Some(item.clone()),
            _ => None,
        })
        .expect("native reasoning item captured");
    assert_eq!(captured.backend, "responses");
    assert_eq!(captured.kind, "reasoning");
    assert_eq!(captured.payload["encrypted_content"], "enc_blob_123");

    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input_tokens, 500);
    assert_eq!(usage.cache_read_tokens, 2000);
    assert!(!usage.cache_write_known);
    assert_eq!(usage.quota_bucket_id, Some(QuotaBucketId::new("openai:api")));
    // native_items are replayed when stripping is turned off; a lone Block::Reasoning never becomes a reasoning item.
    let mut replay_req = req.clone();
    let mut asst_with_native =
        sample_message("a_nat", 2, Role::Assistant, vec![Block::Text { text: "after".into() }], false, false);
    asst_with_native.native_items.push(captured);
    let asst_summary_only = sample_message(
        "a_sum",
        3,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "plain summary only".into(), signature: None },
            Block::Text { text: "no reasoning item".into() },
        ],
        false,
        false,
    );
    replay_req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "hi".into() }], true, false),
        asst_with_native,
        asst_summary_only,
    ];
    let mut preserve_config = responses_test_config();
    preserve_config.strip_historical_thinking = false;
    let preserve = ResponsesProvider::new(preserve_config);
    assert!(!preserve.capabilities().can_strip_thinking_mid_tool_loop);
    let replay_payload = preserve.build_payload(&replay_req).unwrap();
    let input_items = replay_payload["input"].as_array().unwrap();
    let reasoning_items: Vec<&Value> =
        input_items.iter().filter(|it| it.get("type").and_then(Value::as_str) == Some("reasoning")).collect();
    assert_eq!(reasoning_items.len(), 1, "only captured native reasoning item may be replayed");
    assert_eq!(reasoning_items[0]["encrypted_content"], "enc_blob_123");

    // Off goes out as "none", a model without that level refuses it
    let mut off_req = req;
    off_req.thinking = ThinkingLevel::Off;
    let off_payload = provider.build_payload(&off_req).unwrap();
    assert_eq!(off_payload["reasoning"]["effort"], "none");
    assert!(off_payload.get("include").is_none());

    let mut o3_off = base_prepared_request("openai", "o3");
    o3_off.thinking = ThinkingLevel::Off;
    assert!(matches!(provider.build_payload(&o3_off), Err(ProviderError::CapabilityUnsupported { .. })));

    for (model, expected) in [("gpt-6-sol", "max"), ("gpt-5", "high"), ("o3", "high"), ("custom-model", "xhigh")] {
        let mut request = base_prepared_request("openai", model);
        request.thinking = ThinkingLevel::Max;
        assert_eq!(provider.build_payload(&request).unwrap()["reasoning"]["effort"], expected, "{model}");
    }
    let mut request = base_prepared_request("openai", "gpt-4.1");
    request.thinking = ThinkingLevel::Max;
    assert!(provider.build_payload(&request).unwrap().get("reasoning").is_none());

    let mut gpt5_xhigh = base_prepared_request("openai", "gpt-5");
    gpt5_xhigh.thinking = ThinkingLevel::XHigh;
    assert!(matches!(provider.build_payload(&gpt5_xhigh), Err(ProviderError::CapabilityUnsupported { .. })));
}

#[test]
fn gpt5_and_gpt5_mini_off_returns_capability_unsupported() {
    let rsp = ResponsesProvider::new(responses_test_config());
    let chat = ChatCompletionsProvider::new(openai_chat_test_config());

    for model_id in ["gpt-5", "gpt-5-mini"] {
        let mut req = base_prepared_request("openai", model_id);
        req.thinking = ThinkingLevel::Off;
        assert!(
            matches!(rsp.build_payload(&req), Err(ProviderError::CapabilityUnsupported { .. })),
            "Responses {model_id} Off must return CapabilityUnsupported (never minimal)"
        );
        assert!(
            matches!(chat.build_payload(&req), Err(ProviderError::CapabilityUnsupported { .. })),
            "ChatCompletions {model_id} Off must return CapabilityUnsupported (never minimal)"
        );
    }
}

#[tokio::test]
async fn responses_never_forwards_credentials_echoed_in_split_sse_errors() {
    let bytes = format!("data: {}\n\n", json!({"type":"error","message":DUMMY_TEST_KEY}));
    let transport = FakeTransport::new([in_chunks(bytes.into_bytes(), 2)]);
    let provider = ResponsesProvider::with_transport(responses_test_config(), transport);
    let wire = provider.prepare(base_prepared_request("ds", "deepseek-flash")).unwrap();
    let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
    assert!(matches!(events.first(), Some(Err(ProviderError::Protocol { .. }))));
    assert!(!format!("{events:?}").contains(DUMMY_TEST_KEY));
}

#[tokio::test]
async fn responses_error_events_report_the_message_and_code() {
    async fn failure(raw: &str) -> String {
        let events = collect_model_events(sse_bytes_to_model_stream(
            chunks(raw.as_bytes().to_vec(), 16),
            harness_providers::ResponsesStreamDecoder::new(QuotaBucketId::new("openai:api")),
            CancellationToken::new(),
        ))
        .await;
        match events.iter().find_map(|r| r.as_ref().err()) {
            Some(
                ProviderError::Protocol { message }
                | ProviderError::RateLimited { message, .. }
                | ProviderError::Transport { message, retryable: true },
            ) => message.clone(),
            other => panic!("expected an upstream error, got {other:?}"),
        }
    }
    // Top-level error event: message and code sit on the event itself.
    assert_eq!(
        failure("event: error\ndata: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"Rate limit reached for requests\",\"param\":null,\"sequence_number\":3}\n\n").await,
        "Rate limit reached for requests (rate_limit_exceeded)",
    );
    // response.failed: the error is nested under response.error.
    assert_eq!(
        failure("event: response.failed\ndata: {\"type\":\"response.failed\",\"sequence_number\":5,\"response\":{\"id\":\"resp_1\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"The model failed to generate a response\"}}}\n\n").await,
        "The model failed to generate a response (server_error)",
    );
    // A code already named in the message is not repeated; a bare event still fails with a generic reason.
    assert_eq!(
        failure("event: error\ndata: {\"type\":\"error\",\"code\":\"invalid_prompt\",\"message\":\"invalid_prompt: empty input\",\"sequence_number\":1}\n\n").await,
        "invalid_prompt: empty input",
    );
    assert_eq!(
        failure("event: error\ndata: {\"type\":\"error\",\"code\":null,\"sequence_number\":1}\n\n").await,
        "Responses stream error"
    );
}

#[tokio::test]
async fn stable_developer_prefix_preserves_literal_guidance_and_history() {
    use harness_types::backend::StableDeveloperPrefix;

    let mut config = responses_test_config();
    config.stable_developer_prefix = true;
    let bytes = recorded("responses_stream.sse");
    let transport = FakeTransport::new([in_chunks(bytes.clone(), 64), in_chunks(bytes, 64)]);
    let provider = ResponsesProvider::with_transport(config, transport.clone());
    let table = CapabilityTable::default();
    let mut req = base_prepared_request("openai", "gpt-6.3-astra");
    req.thinking = ThinkingLevel::Max;
    req.system_layers = vec!["保留原文\r\n".into(), "".into(), "Check evidence.".into()];
    let stable = StableDeveloperPrefix::capture(&req.system_layers).unwrap();
    req.system_layers.push("Run A: keep short.".into());
    req.messages.push(sample_message(
        "call",
        4,
        Role::Assistant,
        vec![Block::ToolUse {
            call_id: CallId::new("call-stable"),
            name: "read".into(),
            input: json!({"path":"fixture"}),
            rationale: None,
        }],
        true,
        false,
    ));
    req.messages.push(sample_message(
        "result",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("call-stable"),
            content: "fixture output".into(),
            is_error: false,
            images: vec![],
            artifact_ref: None,
        }],
        true,
        false,
    ));
    req.messages.push(sample_message(
        "system",
        6,
        Role::System,
        vec![
            Block::Text { text: "Late system annotation.".into() },
            Block::SystemSquash { summary: "Squash summary.".into(), squashed_through_seq: 3 },
        ],
        true,
        false,
    ));

    let legacy = provider.prepare(req.clone()).unwrap();
    let first = provider.prepare_with_stable_developer_prefix(req.clone(), &table, &stable).unwrap();
    req.system_layers[3] = "Run B: show work.".into();
    req.messages.push(sample_message(
        "new-user",
        7,
        Role::User,
        vec![Block::Text { text: "New user content.".into() }],
        false,
        false,
    ));
    let second = provider.prepare_with_stable_developer_prefix(req.clone(), &table, &stable).unwrap();
    assert_eq!(provider.prepare_with_stable_developer_prefix(req, &table, &stable).unwrap(), second);

    for request in [first.clone(), second.clone()] {
        let stream = provider.start(request, CancellationToken::new()).await.unwrap();
        let events = collect_model_events(stream).await;
        assert!(events.iter().any(|event| matches!(event, Ok(ModelEvent::Finished { .. }))));
    }
    let captured = transport.requests();
    assert_eq!(captured.len(), 2);
    let expected_prefix = r#"{"content":[{"text":"保留原文\r\n\n\nCheck evidence.","type":"input_text"}],"role":"developer","type":"message"}"#;
    for (captured, wire) in captured.iter().zip([&first, &second]) {
        assert_eq!(captured.url, "https://api.openai.com/v1/responses");
        let body = captured.body.json();
        assert_eq!(body, wire.payload);
        assert_eq!(serde_json::to_vec(&body["input"][0]).unwrap(), expected_prefix.as_bytes());
        assert!(body.get("prompt_cache_options").is_none());
        let key = body["prompt_cache_key"].as_str().unwrap();
        assert!(key.starts_with("minar-") && key.len() == 38);
        assert_eq!(body["prompt_cache_key"], first.payload["prompt_cache_key"]);
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"], legacy.payload["reasoning"]);
        assert_eq!(body["tools"], legacy.payload["tools"]);
    }
    assert_eq!(&first.payload["input"].as_array().unwrap()[1..], legacy.payload["input"].as_array().unwrap(),);
    assert_eq!(second.payload["input"].as_array().unwrap().last().unwrap()["role"], "user");
    assert_eq!(first.payload["instructions"], "Run A: keep short.\n\nLate system annotation.\n\nSquash summary.");
    assert_eq!(second.payload["instructions"], "Run B: show work.\n\nLate system annotation.\n\nSquash summary.");
    let restored = format!(
        "{}\n\n{}",
        first.payload["input"][0]["content"][0]["text"].as_str().unwrap(),
        first.payload["instructions"].as_str().unwrap()
    );
    assert_eq!(legacy.payload["instructions"], restored);
    assert_ne!(legacy.wire_hash, first.wire_hash);
}

#[test]
fn stable_developer_prefix_is_gated_by_opt_in_endpoint_wire_model_and_verified_bytes() {
    use harness_types::backend::StableDeveloperPrefix;

    let table = CapabilityTable::default();
    for (flag, base, id, model, mutate, eligible) in [
        (true, "https://api.openai.com", "direct-custom-id", "gpt-6.3-astra", false, true),
        (true, "https://api.openai.com/v1/", "openai", "gpt-6.2-astra", false, true),
        (true, "https://api.openai.com/v1/responses", "openai", "gpt-6.2-sol", false, true),
        (false, "https://api.openai.com", "openai", "gpt-6.3-astra", false, false),
        (true, "https://relay.example/v1", "openai", "gpt-6.3-astra", false, false),
        (true, "https://api.openai.com.relay.example/v1", "openai", "gpt-6.3-astra", false, false),
        (true, "https://api.openai.com/proxy/v1", "openai", "gpt-6.3-astra", false, false),
        (true, "https://api.openai.com:444/v1", "openai", "gpt-6.3-astra", false, false),
        (true, "http://api.openai.com/v1", "openai", "gpt-6.3-astra", false, false),
        (true, "https://api.openai.com", "chatgpt", "gpt-6.3-astra", false, false),
        (true, "https://api.openai.com", "openai", "gpt-6.1-sol", false, false),
        (true, "https://api.openai.com", "openai", "gpt-6.3-astra-relay", false, false),
        (true, "https://api.openai.com", "openai", "gpt-6.3-astra", true, false),
    ] {
        let provider = ResponsesProvider::with_transport(
            ResponsesConfig { base_url: base.into(), stable_developer_prefix: flag, ..responses_test_config() },
            FakeTransport::new([]),
        );
        let mut req = base_prepared_request(id, model);
        let hint = StableDeveloperPrefix::capture(&req.system_layers).unwrap();
        if mutate {
            req.system_layers.remove(0);
            req.system_layers.push("turn-scoped: never make this standing".into());
        }
        let legacy = provider.prepare_with_capability_table(req.clone(), &table).unwrap();
        let candidate = provider.prepare_with_stable_developer_prefix(req, &table, &hint).unwrap();
        if eligible {
            assert_eq!(candidate.payload["input"][0]["role"], "developer");
            assert!(candidate.payload.get("instructions").is_none());
        } else {
            assert_eq!(candidate, legacy, "{flag} {base} {id} {model} {mutate}");
        }
    }
    assert!(!ResponsesConfig::default().stable_developer_prefix);
}
