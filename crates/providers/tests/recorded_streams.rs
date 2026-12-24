//! Recorded SSE fixture, regression & negative-case integration tests (W07, zero network, zero real keys).

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_core::Stream;
use harness_providers::anthropic::{count_cache_breakpoints, ANTHROPIC_CONTEXT_MANAGEMENT_BETA};
use harness_providers::{
    parse_retry_after_ms, resolve_quota_bucket, resolve_v1_endpoint, sse_bytes_to_model_stream,
    sse_bytes_to_model_stream_with_idle_timeout, validate_anthropic_effort, AnthropicConfig, AnthropicMaxEffort,
    AnthropicProvider, AnthropicStreamDecoder, BoxFuture, CapabilityTable, ChannelTtlConfig, ChatCompletionsConfig,
    ChatCompletionsProvider, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTimeoutConfig, HttpTransport,
    HttpTransportError, ImageResolver, ModelStream, NormalizedUsage, RequestProvider, ReqwestTransport,
    ResponsesConfig, ResponsesProvider, RetryPolicy, SseEventDecoder, SseParser,
};
use harness_types::features::tool_surface;
use harness_types::{
    BlobRef, Block, CallId, DeviceId, Message, MessageId, ModelEvent, NativeItem, PreparedRequest, Provenance,
    ProviderError, ProviderId, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel, Tier, ToolSurfaceMode,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const DUMMY_TEST_KEY: &str = "sk-test-dummy-000000";

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name);
    std::fs::read(&path).expect("fixture file should exist")
}

fn chunked_byte_stream(bytes: Vec<u8>, chunk_size: usize) -> harness_providers::ByteChunkStream {
    let size = chunk_size.max(1);
    let chunks: Vec<Result<Bytes, ProviderError>> = bytes.chunks(size).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    Box::pin(VecStream { items: chunks.into() })
}

struct VecStream {
    items: VecDeque<Result<Bytes, ProviderError>>,
}

impl Stream for VecStream {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.items.pop_front())
    }
}

struct NeverReadyStream;

impl Stream for NeverReadyStream {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(self: std::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Pending
    }
}

async fn collect_model_events(mut stream: ModelStream) -> Vec<Result<ModelEvent, ProviderError>> {
    let mut out = Vec::new();
    while let Some(item) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        out.push(item);
    }
    out
}

enum MockOutcome {
    StreamChunks { bytes: Vec<u8>, chunk_size: usize },
    PendingForever,
    Error(HttpTransportError),
}

struct MockTransport {
    outcomes: Mutex<VecDeque<MockOutcome>>,
    seen_requests: Mutex<Vec<HttpRequestSpec>>,
}

impl MockTransport {
    fn with_outcomes(outcomes: Vec<MockOutcome>) -> Arc<Self> {
        Arc::new(Self { outcomes: Mutex::new(outcomes.into()), seen_requests: Mutex::new(Vec::new()) })
    }

    fn single_stream(bytes: Vec<u8>, chunk_size: usize) -> Arc<Self> {
        Self::with_outcomes(vec![MockOutcome::StreamChunks { bytes, chunk_size }])
    }

    fn request_count(&self) -> usize {
        self.seen_requests.lock().unwrap().len()
    }
}

impl HttpTransport for MockTransport {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        self.seen_requests.lock().unwrap().push(req);
        let next = self.outcomes.lock().unwrap().pop_front();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(HttpTransportError::Cancelled);
            }
            match next {
                Some(MockOutcome::StreamChunks { bytes, chunk_size }) => {
                    Ok(HttpSseResponse { status: 200, stream: chunked_byte_stream(bytes, chunk_size) })
                }
                Some(MockOutcome::PendingForever) => {
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(NeverReadyStream) })
                }
                Some(MockOutcome::Error(err)) => Err(err),
                None => Err(HttpTransportError::Transport { message: "mock exhausted".to_owned(), retryable: false }),
            }
        })
    }
}

struct MapImageResolver {
    blobs: HashMap<String, Vec<u8>>,
}

impl MapImageResolver {
    fn with_blob(blob: &BlobRef, bytes: &[u8]) -> Arc<Self> {
        let mut blobs = HashMap::new();
        blobs.insert(blob.blake3.clone(), bytes.to_vec());
        Arc::new(Self { blobs })
    }
}

impl ImageResolver for MapImageResolver {
    fn resolve(&self, blob: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        self.blobs.get(&blob.blake3).cloned().ok_or_else(|| ProviderError::CapabilityUnsupported {
            capability: format!("image blob {} missing", blob.rev_short),
        })
    }
}

fn anthropic_test_config() -> AnthropicConfig {
    let mut cfg = AnthropicConfig::default();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

fn responses_test_config() -> ResponsesConfig {
    let mut cfg = ResponsesConfig::default();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

fn openai_chat_test_config() -> ChatCompletionsConfig {
    let mut cfg = ChatCompletionsConfig::openai();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

fn deepseek_chat_test_config() -> ChatCompletionsConfig {
    let mut cfg = ChatCompletionsConfig::deepseek();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

fn sample_message(id: &str, seq: u64, role: Role, blocks: Vec<Block>, complete: bool, is_pinned: bool) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: match role {
            Role::User | Role::Tool => Provenance::User { device_id: DeviceId::new("dev_local") },
            Role::Assistant => Provenance::Model {
                provider_id: ProviderId::new("anthropic"),
                model_id: "claude-opus-5-5".to_owned(),
                tier: Tier::High,
            },
            Role::System => Provenance::CoreSynthetic,
        },
        is_pinned,
        complete,
        native_items: Vec::new(),
    }
}

// 所有原生 API 都须保留系统折叠前缀 / Every native API must retain system squash prefixes.
#[test]
fn w17_system_squash_is_present_in_all_native_wire_prefixes() {
    let marker = "W17_NATIVE_SNAPSHOT_DIFF";
    let mut request = base_prepared_request("openai", "gpt-4o");
    request.thinking = ThinkingLevel::Off;
    let mut squash = request.messages[0].clone();
    squash.role = Role::System;
    squash.blocks = vec![Block::SystemSquash { summary: marker.into(), squashed_through_seq: 42 }];
    request.messages.insert(0, squash);
    let responses = ResponsesProvider::new(ResponsesConfig::default()).build_payload(&request).unwrap();
    assert!(responses["instructions"].as_str().unwrap().contains(marker));
    let chat = ChatCompletionsProvider::new(ChatCompletionsConfig::default()).build_payload(&request).unwrap();
    assert!(chat["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "system" && m["content"].as_str().is_some_and(|t| t.contains(marker))));
    request.provider_id = ProviderId::new("anthropic");
    request.model_id = "claude-haiku-4-5".into();
    let anthropic = AnthropicProvider::new(anthropic_test_config()).build_payload(&request).unwrap();
    assert!(anthropic["system"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["text"].as_str().is_some_and(|t| t.contains(marker))));
}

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

fn base_prepared_request(provider: &str, model: &str) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("sess_w07"),
        run_id: RunId::new("run_01"),
        step_id: StepId::new("step_01"),
        provider_id: ProviderId::new(provider),
        model_id: model.to_owned(),
        tier: Tier::High,
        thinking: ThinkingLevel::High,
        quota_bucket_id: QuotaBucketId::new(""),
        system_layers: vec![
            "Layer 1: core discipline".to_owned(),
            "Layer 2: project anchor".to_owned(),
            "Layer 3: handoff base".to_owned(),
        ],
        messages: vec![
            sample_message(
                "m1",
                1,
                Role::User,
                vec![Block::Text { text: "Inspect Cargo.toml".to_owned() }],
                true,
                false,
            ),
            sample_message(
                "m2",
                2,
                Role::Assistant,
                vec![
                    Block::Reasoning { text: "historical thought".to_owned(), signature: Some("sig_hist".to_owned()) },
                    Block::Text { text: "Reading Cargo.toml".to_owned() },
                ],
                true,
                false,
            ),
            sample_message("m3", 3, Role::User, vec![Block::Text { text: "Continue".to_owned() }], false, false),
        ],
        tools_schema: tool_surface(ToolSurfaceMode::Compact2),
        max_output_tokens: 32_000,
    }
}

#[tokio::test]
async fn offline_verification_wire_preserves_verdicts_and_call_ids() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    fn frame(sse: &mut String, kind: &str, mut payload: Value) {
        payload["type"] = json!(kind);
        sse.push_str(&format!("event: {kind}\ndata: {payload}\n\n"));
    }

    fn reply(id: &str, tool_cases: &[Value], stop_reason: &str) -> MockOutcome {
        let mut sse = String::new();
        frame(
            &mut sse,
            "message_start",
            json!({
                "message": {"id": id, "type": "message", "role": "assistant",
                    "usage": {"input_tokens": 11, "output_tokens": 0}}
            }),
        );
        for (index, case) in tool_cases.iter().enumerate() {
            frame(
                &mut sse,
                "content_block_start",
                json!({
                    "index": index,
                    "content_block": {"type":"tool_use", "id":case["id"], "name":"run_code", "input":{}}
                }),
            );
            frame(
                &mut sse,
                "content_block_delta",
                json!({
                    "index": index,
                    "delta": {"type":"input_json_delta", "partial_json":case["input"].to_string()}
                }),
            );
            frame(&mut sse, "content_block_stop", json!({"index": index}));
        }
        frame(
            &mut sse,
            "message_delta",
            json!({
                "delta": {"stop_reason":stop_reason, "stop_sequence":null},
                "usage": {"output_tokens":4}
            }),
        );
        frame(&mut sse, "message_stop", json!({}));
        MockOutcome::StreamChunks { bytes: sse.into_bytes(), chunk_size: 17 }
    }

    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../../bridge/mcp/fixtures/verification-wire.json")).unwrap();
    let transport = MockTransport::with_outcomes(vec![
        reply("msg_offline_actions", &cases, "tool_use"),
        reply("msg_offline_done", &[], "end_turn"),
    ]);
    let provider = AnthropicProvider::with_transport(anthropic_test_config(), transport.clone());
    let mut request = base_prepared_request("anthropic", "claude-opus-5-5");
    let mut features = HarnessFeatures::ultra_saver();
    features.targeted_verify = true;
    features.proof_carrying_patch = true;
    request.tools_schema = tool_surface_for_features(&features);
    request.messages.truncate(1);
    let stream = provider.start(provider.prepare(request.clone()).unwrap(), CancellationToken::new()).await.unwrap();
    let events = collect_model_events(stream).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        events.last(), Some(ModelEvent::Finished { finish_reason, .. }) if finish_reason == "tool_calls"
    ));
    let calls: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCall { call_id, name, input } => {
                Some(Block::ToolUse { call_id, name, input, rationale: None })
            }
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), cases.len());
    let mut results = Vec::new();
    for (call, case) in calls.iter().zip(&cases) {
        let Block::ToolUse { call_id, name, input, .. } = call else { unreachable!() };
        assert_eq!(call_id.as_str(), case["id"].as_str().unwrap());
        assert_eq!(name, "run_code");
        assert_eq!(input, &case["input"]);
        results.push(Block::ToolResult {
            call_id: call_id.clone(),
            content: case["result"].to_string(),
            is_error: case["is_error"].as_bool().unwrap(),
            artifact_ref: None,
            images: Vec::new(),
        });
    }
    // Inject tool outputs directly. Never evaluate the supplied run_code.
    request.messages.extend([
        sample_message("offline_calls", 2, Role::Assistant, calls, true, false),
        sample_message("offline_results", 3, Role::Tool, results, true, false),
    ]);
    request.step_id = StepId::new("step_02");
    let stream = provider.start(provider.prepare(request).unwrap(), CancellationToken::new()).await.unwrap();
    let events = collect_model_events(stream).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        events.last(), Some(ModelEvent::Finished { native_finish_reason: Some(reason), .. }) if reason == "end_turn"
    ));

    let seen = transport.seen_requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let before = &seen[0].body;
    let after = &seen[1].body;
    assert_eq!(before["system"], after["system"]);
    assert_eq!(before["tools"], after["tools"]);
    let description = before["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "run_code").unwrap()
        ["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("require_exact") && description.contains("proof_paths"));
    let wire_results = |payload: &Value| -> Vec<(Value, Value, Value, Value)> {
        payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|msg| {
                msg["content"].as_array().unwrap().iter().filter(|block| block["type"] == "tool_result").map(|block| {
                    (
                        msg["role"].clone(),
                        block["tool_use_id"].clone(),
                        block["is_error"].clone(),
                        block["content"].clone(),
                    )
                })
            })
            .collect()
    };
    assert!(wire_results(before).is_empty());
    assert_eq!(
        wire_results(after),
        cases
            .iter()
            .map(|case| (
                json!("user"),
                case["id"].clone(),
                case["is_error"].clone(),
                json!(case["result"].to_string())
            ))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn transient_stream_rejections_retry_only_before_content() {
    let chunk = |bytes| MockOutcome::StreamChunks { bytes, chunk_size: 32 };
    for partial in [false, true] {
        let mut data = String::new();
        if partial {
            data.push_str("data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"first\"}}\n\n");
        }
        data.push_str("data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n");
        let transport =
            MockTransport::with_outcomes(vec![chunk(data.into_bytes()), chunk(fixture_bytes("anthropic_stream.sse"))]);
        let mut config = anthropic_test_config();
        config.retry_policy.initial_backoff_ms = 0;
        config.retry_policy.max_retries = 1;
        let provider = AnthropicProvider::with_transport(config, transport.clone());
        let wire = provider.prepare(base_prepared_request("anthropic", "claude-opus-5-5")).unwrap();
        let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
        assert_eq!(transport.request_count(), if partial { 1 } else { 2 });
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
        let transport =
            MockTransport::with_outcomes(vec![chunk(error.into_bytes()), chunk(fixture_bytes("responses_stream.sse"))]);
        let mut config = responses_test_config();
        config.retry_policy.initial_backoff_ms = 0;
        config.retry_policy.max_retries = 1;
        let provider = ResponsesProvider::with_transport(config, transport.clone());
        let wire = provider.prepare(base_prepared_request("openai", "gpt-6-sol")).unwrap();
        let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
        assert!(events.iter().all(Result::is_ok), "{code}");
        assert_eq!(transport.request_count(), 2);
    }

    let error = "data: {\"error\":{\"code\":502,\"message\":\"upstream unavailable\"}}\n\n";
    let transport = MockTransport::with_outcomes(vec![
        chunk(error.as_bytes().to_vec()),
        chunk(fixture_bytes("chat_completions_openai.sse")),
    ]);
    let mut config = openai_chat_test_config();
    config.retry_policy.initial_backoff_ms = 0;
    config.retry_policy.max_retries = 1;
    let provider = ChatCompletionsProvider::with_transport(config, transport.clone());
    let wire = provider.prepare(base_prepared_request("openai", "gpt-6-sol")).unwrap();
    let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(transport.request_count(), 2);
}

#[tokio::test]
async fn anthropic_recorded_stream_parses_thinking_native_item_tool_and_usage() {
    let raw = fixture_bytes("anthropic_stream.sse");
    let transport = MockTransport::single_stream(raw, 5);
    let provider = AnthropicProvider::with_transport(anthropic_test_config(), transport.clone());

    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let wire = provider.prepare(req).expect("prepare succeeds");
    let stream = provider.start(wire, CancellationToken::new()).await.expect("stream starts");
    let events: Vec<ModelEvent> =
        collect_model_events(stream).await.into_iter().map(|r| r.expect("no stream error")).collect();

    assert_eq!(events.first(), Some(&ModelEvent::ContextSnapshot { input_tokens: 2260 }));
    assert!(events.contains(&ModelEvent::ReasoningDelta { text: "先检查边界条件，再调用工具。".to_owned() }));
    assert!(events.contains(&ModelEvent::NativeItemCaptured {
        item: NativeItem {
            backend: "anthropic".to_owned(),
            kind: "thinking".to_owned(),
            payload: json!({
                "type": "thinking",
                "thinking": "先检查边界条件，再调用工具。",
                "signature": "sig_sanitized_001",
            }),
        }
    }));
    assert!(events.contains(&ModelEvent::TextDelta { text: "中文测试 🚀 café".to_owned() }));
    assert!(events.contains(&ModelEvent::ToolCall {
        call_id: CallId::new("toolu_01"),
        name: "run_code".to_owned(),
        input: json!({ "code": "console.log(42)" }),
    }));

    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event emitted");
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.cache_read_tokens, 1800);
    assert_eq!(usage.cache_write_tokens, 340);
    assert!(usage.cache_write_known);
    assert_eq!(usage.output_tokens, 92);
    assert_eq!(usage.quota_bucket_id, Some(QuotaBucketId::new("anthropic:api")));

    assert!(matches!(
        events.last(),
        Some(ModelEvent::Finished {
            finish_reason,
            native_finish_reason: Some(native),
        }) if finish_reason == "tool_calls" && native == "tool_use"
    ));
}

#[test]
fn anthropic_a1_model_thinking_mapping_and_unsupported_errors() {
    let provider = AnthropicProvider::new(anthropic_test_config());

    // claude-opus-5-5: thinking 不能关 (Off -> CapabilityUnsupported); adaptive + low/medium/high/xhigh/max 均支持
    let mut req_opus = base_prepared_request("anthropic", "claude-opus-5-5");
    req_opus.thinking = ThinkingLevel::High;
    let p_high = provider.build_payload(&req_opus).unwrap();
    assert_eq!(p_high["thinking"], json!({"type": "adaptive"}));
    assert_eq!(p_high["output_config"], json!({"effort": "high"}));

    req_opus.thinking = ThinkingLevel::XHigh;
    let p_xhigh = provider.build_payload(&req_opus).unwrap();
    assert_eq!(p_xhigh["output_config"], json!({"effort": "xhigh"}));
    req_opus.thinking = ThinkingLevel::Max;
    let p_max = provider.build_payload(&req_opus).unwrap();
    assert_eq!(p_max["thinking"], json!({"type": "adaptive"}));
    assert_eq!(p_max["output_config"], json!({"effort": "max"}));

    req_opus.thinking = ThinkingLevel::Off;
    let err_opus_off = provider.build_payload(&req_opus).unwrap_err();
    assert!(matches!(err_opus_off, ProviderError::CapabilityUnsupported { .. }));

    // claude-sonnet-5-5: Off -> {"type":"between_tools"}（不带任何其它字段）；XHigh 支持且 effort <= high
    let mut req_sonnet = base_prepared_request("anthropic", "claude-sonnet-5-5");
    req_sonnet.thinking = ThinkingLevel::Off;
    let p_sonnet_off = provider.build_payload(&req_sonnet).unwrap();
    assert_eq!(p_sonnet_off["thinking"], json!({"type": "between_tools"}));
    assert_eq!(p_sonnet_off["thinking"].as_object().unwrap().len(), 1);
    assert!(p_sonnet_off.get("output_config").is_none());

    req_sonnet.thinking = ThinkingLevel::Max;
    let p_sonnet_xhigh = provider.build_payload(&req_sonnet).unwrap();
    assert_eq!(p_sonnet_xhigh["thinking"], json!({"type": "adaptive"}));
    assert_eq!(p_sonnet_xhigh["output_config"], json!({"effort": "high"}));
    assert!(matches!(
        validate_anthropic_effort("claude-sonnet-5-5", AnthropicMaxEffort::High, "max"),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));

    // claude-haiku-5-5: Off -> {"type":"disabled"}；XHigh 支持且 effort <= high
    let mut req_haiku = base_prepared_request("anthropic", "claude-haiku-5-5");
    req_haiku.thinking = ThinkingLevel::Off;
    let p_haiku_off = provider.build_payload(&req_haiku).unwrap();
    assert_eq!(p_haiku_off["thinking"], json!({"type": "disabled"}));
    assert!(p_haiku_off.get("output_config").is_none());

    req_haiku.thinking = ThinkingLevel::XHigh;
    let p_haiku_xhigh = provider.build_payload(&req_haiku).unwrap();
    assert_eq!(p_haiku_xhigh["thinking"], json!({"type": "adaptive"}));
    assert_eq!(p_haiku_xhigh["output_config"], json!({"effort": "high"}));
    assert!(matches!(
        validate_anthropic_effort("claude-haiku-5-5", AnthropicMaxEffort::High, "xhigh"),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));

    // claude-fable-5-2: Off -> CapabilityUnsupported（绝不发 disabled）
    let mut req_fable = base_prepared_request("anthropic", "claude-fable-5-2");
    req_fable.thinking = ThinkingLevel::Off;
    let err_fable = provider.build_payload(&req_fable).unwrap_err();
    assert!(matches!(err_fable, ProviderError::CapabilityUnsupported { .. }));
}

#[test]
fn anthropic_a2_turn_and_tool_loop_thinking_retention_and_clear_thinking() {
    let mut req = base_prepared_request("anthropic", "claude-fable-5-2");
    // 在活跃用户回合 m3 之后加入工具调用轮次（m4 complete=true 与 m5 tool_result）
    req.messages.push(sample_message(
        "m4",
        4,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "active tool loop thought".to_owned(), signature: Some("sig_active".to_owned()) },
            Block::ToolUse {
                call_id: CallId::new("c1"),
                name: "read".to_owned(),
                input: json!({"path": "Cargo.toml"}),
                rationale: None,
            },
        ],
        true,
        false,
    ));
    req.messages.push(sample_message(
        "m5",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("c1"),
            content: "ok".to_owned(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        true,
        false,
    ));

    // 默认：不清除也不剥离，历史思维原样保留
    let provider = AnthropicProvider::new(anthropic_test_config());
    let p_default = provider.build_payload(&req).unwrap();
    assert!(p_default.get("context_management").is_none());
    assert!(p_default["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["type"] == "thinking" && b["signature"] == "sig_hist"));
    assert!(!provider.capabilities().can_strip_thinking_in_window);

    // 模式 1：启用服务端 clear_thinking_20251015 -> 不在客户端改写历史前缀
    let mut cfg_server = anthropic_test_config();
    cfg_server.strip_historical_thinking = true;
    cfg_server.emit_clear_thinking_edit = true;
    let p_server = AnthropicProvider::new(cfg_server).build_payload(&req).unwrap();
    assert_eq!(p_server["context_management"]["edits"][0]["type"], "clear_thinking_20251015");
    let m2_blocks = p_server["messages"][1]["content"].as_array().unwrap();
    assert!(m2_blocks.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_hist"));
    let m4_blocks = p_server["messages"][3]["content"].as_array().unwrap();
    assert!(m4_blocks.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_active"));

    // 模式 2：关闭服务端 Edit 且启用剥离 -> 仅剥离 active_turn_start 之前的历史回合 m2，活跃工具循环 m4 必须保留
    let mut cfg_client = anthropic_test_config();
    cfg_client.strip_historical_thinking = true;
    cfg_client.emit_clear_thinking_edit = false;
    let p_client = AnthropicProvider::new(cfg_client).build_payload(&req).unwrap();
    assert!(p_client.get("context_management").is_none());
    let m2_stripped = p_client["messages"][1]["content"].as_array().unwrap();
    assert!(!m2_stripped.iter().any(|b| b["type"] == "thinking"));
    let m4_kept = p_client["messages"][3]["content"].as_array().unwrap();
    assert!(m4_kept.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_active"));
}

#[test]
fn anthropic_a3_redacted_thinking_replay_and_no_unsigned_forgery() {
    let mut decoder = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    let mut events = Vec::new();
    let sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque_blob_xyz\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let mut parser = SseParser::new();
    for ev in parser.push_bytes(sse.as_bytes()).unwrap() {
        events.extend(decoder.on_sse_event(ev).unwrap());
    }
    let captured = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::NativeItemCaptured { item } => Some(item.clone()),
            _ => None,
        })
        .expect("redacted_thinking captured");
    assert_eq!(captured.backend, "anthropic");
    assert_eq!(captured.kind, "redacted_thinking");
    assert_eq!(captured.payload["data"], "opaque_blob_xyz");

    // 重放：redacted_thinking 原样保留；无 signature 的 Block::Reasoning 严禁伪造无签名 thinking 块
    let mut cfg = anthropic_test_config();
    cfg.strip_historical_thinking = false;
    let provider = AnthropicProvider::new(cfg);
    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    let mut asst_redacted = sample_message(
        "m_red",
        2,
        Role::Assistant,
        vec![Block::Text { text: "after redacted".to_owned() }],
        true,
        false,
    );
    asst_redacted.native_items.push(captured);
    let asst_unsigned = sample_message(
        "m_unsigned",
        3,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "unsigned thought must not be forged".to_owned(), signature: None },
            Block::Text { text: "plain text".to_owned() },
        ],
        true,
        false,
    );
    req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "q1".into() }], true, false),
        asst_redacted,
        asst_unsigned,
        sample_message("u2", 4, Role::User, vec![Block::Text { text: "q2".into() }], false, false),
    ];
    let payload = provider.build_payload(&req).unwrap();
    let m1_blocks = payload["messages"][1]["content"].as_array().unwrap();
    assert_eq!(m1_blocks[0]["type"], "redacted_thinking");
    assert_eq!(m1_blocks[0]["data"], "opaque_blob_xyz");
    let m2_blocks = payload["messages"][2]["content"].as_array().unwrap();
    assert!(!m2_blocks.iter().any(|b| b["type"] == "thinking"), "unsigned thinking must never be forged");
}

#[test]
fn anthropic_a4_context_management_auto_injects_and_dedups_beta_header() {
    let mut cfg = anthropic_test_config();
    cfg.strip_historical_thinking = true;
    cfg.beta_headers = vec![
        "interleaved-thinking-2025-05-14".to_owned(),
        format!("  {} , interleaved-thinking-2025-05-14 ", ANTHROPIC_CONTEXT_MANAGEMENT_BETA),
    ];
    let provider = AnthropicProvider::new(cfg);
    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let payload = provider.build_payload(&req).unwrap();
    assert!(payload.get("context_management").is_some());
    let headers = provider.build_headers(&payload).unwrap();
    let beta_val = headers
        .iter()
        .find(|(k, _)| k == "anthropic-beta")
        .map(|(_, v)| v.as_str())
        .expect("anthropic-beta header present");
    let parts: Vec<&str> = beta_val.split(',').collect();
    assert_eq!(parts, vec!["interleaved-thinking-2025-05-14", ANTHROPIC_CONTEXT_MANAGEMENT_BETA]);

    // 无 context_management 且未配置 beta_headers 时不应多余注入 beta 头
    let mut cfg_off = anthropic_test_config();
    cfg_off.emit_clear_thinking_edit = false;
    let prov_off = AnthropicProvider::new(cfg_off);
    let payload_off = prov_off.build_payload(&req).unwrap();
    assert!(payload_off.get("context_management").is_none());
    let headers_off = prov_off.build_headers(&payload_off).unwrap();
    assert!(!headers_off.iter().any(|(k, _)| k == "anthropic-beta"));
}

#[test]
fn anthropic_a5_cache_breakpoints_never_placed_on_thinking_blocks() {
    let mut cfg = anthropic_test_config();
    cfg.strip_historical_thinking = false;
    let provider = AnthropicProvider::new(cfg);
    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "first user".into() }], true, false),
        sample_message(
            "a1",
            2,
            Role::Assistant,
            vec![Block::Reasoning { text: "thought only".into(), signature: Some("sig_only".into()) }],
            true,
            false,
        ),
        sample_message("u2", 3, Role::User, vec![Block::Text { text: "second user".into() }], false, false),
    ];
    let payload = provider.build_payload(&req).unwrap();
    assert!(count_cache_breakpoints(&payload) <= 4);
    for msg in payload["messages"].as_array().unwrap() {
        for block in msg["content"].as_array().unwrap() {
            let ty = block["type"].as_str().unwrap_or("");
            if ty == "thinking" || ty == "redacted_thinking" {
                assert!(block.get("cache_control").is_none(), "cache_control must never sit on {ty}");
            }
        }
    }
}

#[test]
fn anthropic_a6_tail_breakpoint_lets_each_step_read_the_previous_one() {
    let provider = AnthropicProvider::new(anthropic_test_config());

    // 第一轮：[U1, A1, U2]
    let mut r1 = base_prepared_request("anthropic", "claude-sonnet-5-5");
    r1.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "turn1 user".into() }], true, false),
        sample_message("a1", 2, Role::Assistant, vec![Block::Text { text: "turn1 reply".into() }], true, false),
        sample_message("u2", 3, Role::User, vec![Block::Text { text: "turn2 user".into() }], true, false),
    ];
    let p1 = provider.build_payload(&r1).unwrap();
    assert!(count_cache_breakpoints(&p1) <= 4);
    assert!(p1["tools"].as_array().unwrap().last().unwrap().get("cache_control").is_some());
    assert!(p1["system"][0].get("cache_control").is_some());
    assert!(p1["system"].as_array().unwrap().last().unwrap().get("cache_control").is_some());
    assert!(p1["messages"][2]["content"][0].get("cache_control").is_some(), "the last breakpoint follows the tail");
    assert!(p1["messages"][0]["content"][0].get("cache_control").is_none());

    // 第二轮：在第一轮基础上追加一轮工具对话 [A2(tool_use), T2(tool_result)]
    let mut r2 = r1.clone();
    r2.messages.push(sample_message(
        "a2",
        4,
        Role::Assistant,
        vec![Block::ToolUse {
            call_id: CallId::new("call_a6"),
            name: "run_code".into(),
            input: json!({"code": "1+1"}),
            rationale: None,
        }],
        true,
        false,
    ));
    r2.messages.push(sample_message(
        "t2",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("call_a6"),
            content: "2".into(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        true,
        false,
    ));
    let p2 = provider.build_payload(&r2).unwrap();
    assert!(count_cache_breakpoints(&p2) <= 4);

    assert!(p2["messages"][4]["content"][0].get("cache_control").is_some(), "a tool result carries it inside the loop");

    // 前一步写入缓存的内容，在后一步里必须逐字节不变（断点标记不属于内容）。
    let without_markers = |payload: &Value| {
        let mut payload = payload.clone();
        for key in ["tools", "system"] {
            for block in payload[key].as_array_mut().unwrap() {
                block.as_object_mut().unwrap().remove("cache_control");
            }
        }
        for message in payload["messages"].as_array_mut().unwrap() {
            for block in message["content"].as_array_mut().unwrap() {
                block.as_object_mut().unwrap().remove("cache_control");
            }
        }
        payload
    };
    let (c1, c2) = (without_markers(&p1), without_markers(&p2));
    assert_eq!((&c1["tools"], &c1["system"]), (&c2["tools"], &c2["system"]));
    assert_eq!(c1["messages"].as_array().unwrap()[..], c2["messages"].as_array().unwrap()[..3]);

    // 再追加新用户消息 U3 后，最后一个断点仍跟随尾部
    let mut r3 = r1;
    r3.messages.push(sample_message(
        "a2",
        4,
        Role::Assistant,
        vec![Block::Text { text: "reply2".into() }],
        true,
        false,
    ));
    r3.messages.push(sample_message(
        "u3",
        5,
        Role::User,
        vec![Block::Text { text: "turn3 user".into() }],
        false,
        false,
    ));
    let p3 = provider.build_payload(&r3).unwrap();
    assert!(count_cache_breakpoints(&p3) <= 4);
    assert!(p3["messages"][2]["content"][0].get("cache_control").is_none());
    assert!(p3["messages"][4]["content"][0].get("cache_control").is_some());
}

#[test]
fn folded_variant_wire_payload_uses_only_the_advertised_model_id() {
    let mut table = CapabilityTable::default();
    table.register_or_fold_provider_models(
        "fixture",
        "responses",
        &["example-low".into(), "example-high".into()],
        &Default::default(),
        None,
    );
    let wire_model = table.expand_model("fixture", "responses", "example", ThinkingLevel::High);
    let mut req = base_prepared_request("fixture", &wire_model);
    req.thinking = ThinkingLevel::High;
    let responses = ResponsesProvider::new(responses_test_config());
    let payload = responses.prepare_with_capability_table(req.clone(), &table).unwrap().payload;
    assert_eq!(payload["model"], "example-high");
    assert!(payload.get("reasoning").is_none());

    let chat = ChatCompletionsProvider::new(ChatCompletionsConfig::openai());
    let payload = chat.prepare_with_capability_table(req, &table).unwrap().payload;
    assert_eq!(payload["model"], "example-high");
    assert!(payload.get("reasoning_effort").is_none());

    let mut request = base_prepared_request("workbuddy", "deepseek-v4.1-flash");
    request.thinking = ThinkingLevel::Off;
    let payload = chat.prepare_with_capability_table(request, &table).unwrap().payload;
    assert_eq!(payload["model"], "deepseek-v4.1-flash");
    assert_eq!(payload["reasoning_effort"], "none");
}

/// A tool step of a reasoning model, as the runtime stores it.
fn reasoning_step(seq: u64, provider_id: &str) -> Message {
    let rationale = format!("tool rationale {seq}");
    let call = Block::ToolUse {
        call_id: CallId::new(format!("call-{seq}")),
        name: "run_code".into(),
        input: json!({"rationale": rationale}),
        rationale: Some(rationale),
    };
    let mut msg = sample_message("assistant", seq, Role::Assistant, vec![call], true, false);
    let native = |kind: &str, payload| NativeItem { backend: "responses".into(), kind: kind.into(), payload };
    msg.native_items = vec![
        native("request_backend", json!({ "provider_id": provider_id })),
        native("reasoning", json!({"id": format!("rs_{seq}"), "encrypted_content": format!("enc-{seq}")})),
    ];
    msg
}

fn tool_result(seq: u64, role: Role) -> Message {
    let result = Block::ToolResult {
        call_id: CallId::new(format!("call-{}", seq - 1)),
        content: "ok".into(),
        is_error: false,
        images: Vec::new(),
        artifact_ref: None,
    };
    sample_message("result", seq, role, vec![result], true, false)
}

fn user_text(seq: u64) -> Message {
    sample_message("user", seq, Role::User, vec![Block::Text { text: format!("turn {seq}") }], true, false)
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
        let transport = MockTransport::with_outcomes(vec![
            MockOutcome::Error(HttpTransportError::Status(refusal)),
            MockOutcome::StreamChunks { bytes: answer.into(), chunk_size: 64 },
        ]);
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
        let requests = transport.seen_requests.lock().unwrap();
        let sent: Vec<_> = requests.iter().map(|request| reasoning_and_calls(&request.body)).collect();
        assert_eq!(sent, [vec!["rs_2", "call-2", "call-2"], vec!["call-2", "call-2"]], "{through_keeper}");
        let next = provider.prepare(req.clone()).unwrap();
        assert_eq!(reasoning_and_calls(&next.payload), ["call-2", "call-2"], "{through_keeper}: remembered");
    }
}

#[tokio::test]
async fn chat_answers_although_the_model_takes_no_pictures() {
    let blob = BlobRef::from_bytes(b"pixels", "image/png");
    let resolver = MapImageResolver::with_blob(&blob, b"pixels");
    let screenshot = harness_types::ToolImage { blob, path: "shot.png".into(), width: 8, height: 4 };
    let mut result = tool_result(3, Role::Tool);
    if let Block::ToolResult { images, .. } = &mut result.blocks[0] {
        images.push(screenshot);
    }
    let mut req = base_prepared_request("custom", "some-model");
    req.messages = vec![user_text(1), reasoning_step(2, "custom"), result];

    let refusal = r#"{"error":{"message":"messages[4].content must be a string","type":"invalid_request_error"}}"#;
    let refusal = HttpStatusFailure { status: 400, retry_after_ms: None, body: refusal.into() };
    let answer =
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n";
    let transport = MockTransport::with_outcomes(vec![
        MockOutcome::Error(HttpTransportError::Status(refusal)),
        MockOutcome::StreamChunks { bytes: answer.into(), chunk_size: 64 },
    ]);
    let provider = ChatCompletionsProvider::with_transport(openai_chat_test_config(), transport.clone())
        .with_image_resolver(resolver);
    let wire = provider.prepare(req.clone()).unwrap();
    let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
    assert_eq!(events.first(), Some(&Ok(ModelEvent::TextDelta { text: "answer".into() })));
    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let roles = |body: &Value| -> Vec<String> {
        let messages = body["messages"].as_array().unwrap().iter();
        messages.map(|message| message["role"].as_str().unwrap().to_owned()).collect()
    };
    let sent: Vec<_> = transport.seen_requests.lock().unwrap().iter().map(|request| roles(&request.body)).collect();
    let text_only = vec!["system", "user", "assistant", "tool"];
    assert_eq!(sent, [[text_only.clone(), vec!["user"]].concat(), text_only.clone()]);
    assert_eq!(roles(&provider.prepare(req.clone()).unwrap().payload), text_only, "remembered for this model");
    req.model_id = "other-model".into();
    assert_eq!(roles(&provider.prepare(req).unwrap().payload).len(), 5, "another model is asked first");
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
    let transport = MockTransport::single_stream(sse.as_bytes().to_vec(), 7);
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
async fn responses_b2_b3_u1_u3_stream_capture_replay_and_validation() {
    // B2: 录制 SSE 含原生 reasoning item（summary + encrypted_content）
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
    let transport = MockTransport::single_stream(sse.as_bytes().to_vec(), 7);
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
    let norm = NormalizedUsage::from_token_usage(QuotaBucketId::new("openai:api"), usage);
    assert_eq!(norm.known_cache_write_tokens(), None);
    assert_eq!(norm.to_recorded_value()["cache_write"], Value::Null);

    // 显式关闭摘除才重放 native_items；仅含 Block::Reasoning 绝不伪造 reasoning item。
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

    // B3: Off 发 "none"，不支持的模型/档位明确报错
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
async fn chat_completions_b1_b3_u1_u2_u3_dialect_tool_loop_and_buckets() {
    // 1. OpenAI 方言：绝不发送 DeepSeek reasoning_content；gpt-6-sol Off 发 "none"；gpt-5/gpt-5-mini Off 报错
    let oai = ChatCompletionsProvider::with_transport(
        openai_chat_test_config(),
        MockTransport::single_stream(fixture_bytes("chat_completions_openai.sse"), 6),
    );
    let mut oai_sol_req = base_prepared_request("openai", "gpt-6-sol");
    oai_sol_req.thinking = ThinkingLevel::Off;
    let oai_off = oai.prepare(oai_sol_req.clone()).unwrap();
    oai_sol_req.thinking = ThinkingLevel::Max;
    assert_eq!(oai.prepare(oai_sol_req).unwrap().payload["reasoning_effort"], "max");
    assert_eq!(oai_off.payload["reasoning_effort"], "none");
    let oai_msgs = oai_off.payload["messages"].as_array().unwrap();
    assert!(oai_msgs.iter().all(|m| m.get("reasoning_content").is_none()));

    let mut oai_req = base_prepared_request("openai", "gpt-5");
    oai_req.thinking = ThinkingLevel::Off;
    assert!(matches!(oai.prepare(oai_req.clone()), Err(ProviderError::CapabilityUnsupported { .. })));

    oai_req.thinking = ThinkingLevel::High;
    let oai_high = oai.prepare(oai_req).unwrap();
    assert_eq!(oai_high.payload["reasoning_effort"], "high");
    let oai_events: Vec<ModelEvent> =
        collect_model_events(oai.start(oai_high, CancellationToken::new()).await.unwrap())
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
    let oai_usage = oai_events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!oai_usage.cache_write_known);
    assert_eq!(oai_usage.quota_bucket_id, Some(QuotaBucketId::new("openai:api")));

    // 2. DeepSeek 方言：默认通道桶为 deepseek:api，仅白名单模型进 deepseek:free_daily；
    //    deepseek-reasoner 拒绝 Off；默认仅活跃工具循环回传 reasoning_content
    assert_eq!(ChatCompletionsConfig::deepseek().default_quota_bucket_id, QuotaBucketId::new("deepseek:api"));
    assert_eq!(
        resolve_quota_bucket(
            &ProviderId::new("deepseek"),
            "deepseek-chat",
            None,
            Some(&QuotaBucketId::new("deepseek:api"))
        )
        .as_str(),
        "deepseek:api"
    );
    assert_eq!(
        resolve_quota_bucket(
            &ProviderId::new("deepseek"),
            "my-free-flash-clone",
            None,
            Some(&QuotaBucketId::new("deepseek:api"))
        )
        .as_str(),
        "deepseek:api"
    );
    assert_eq!(
        resolve_quota_bucket(&ProviderId::new("deepseek"), "ds4.1f", None, Some(&QuotaBucketId::new("deepseek:api")))
            .as_str(),
        "deepseek:free_daily"
    );

    let ds = ChatCompletionsProvider::with_transport(
        deepseek_chat_test_config(),
        MockTransport::single_stream(fixture_bytes("chat_completions_deepseek.sse"), 4),
    );
    let mut ds_reasoner_off = base_prepared_request("deepseek", "deepseek-reasoner");
    ds_reasoner_off.thinking = ThinkingLevel::Off;
    assert!(matches!(ds.build_payload(&ds_reasoner_off), Err(ProviderError::CapabilityUnsupported { .. })));

    let mut ds_req = base_prepared_request("deepseek", "ds4.1f");
    ds_req.messages.push(sample_message(
        "m4_ds",
        4,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "loop reasoning".into(), signature: None },
            Block::ToolUse { call_id: CallId::new("ds_c1"), name: "grep".into(), input: json!({}), rationale: None },
        ],
        true,
        false,
    ));
    ds_req.messages.push(sample_message(
        "m5_ds",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("ds_c1"),
            content: "ok".into(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        true,
        false,
    ));
    assert!(!ds.capabilities().can_strip_thinking_mid_tool_loop);
    let mut preserve_config = deepseek_chat_test_config();
    preserve_config.strip_historical_thinking = false;
    let preserve = ChatCompletionsProvider::new(preserve_config);
    assert!(!preserve.capabilities().can_strip_thinking_mid_tool_loop);
    assert_eq!(preserve.build_payload(&ds_req).unwrap()["messages"][4]["reasoning_content"], "loop reasoning");

    let ds_wire = ds.prepare(ds_req).unwrap();
    let ds_msgs = ds_wire.payload["messages"].as_array().unwrap();
    assert_eq!(ds_msgs[4]["reasoning_content"], "loop reasoning");
    assert!(ds_msgs.iter().enumerate().all(|(i, msg)| i == 4 || msg.get("reasoning_content").is_none()));
    assert_eq!(ds_msgs[4]["tool_calls"][0]["id"], "ds_c1");
    assert_eq!(ds_msgs[5]["tool_call_id"], "ds_c1");

    let ds_events: Vec<ModelEvent> = collect_model_events(ds.start(ds_wire, CancellationToken::new()).await.unwrap())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let ds_usage = ds_events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(ds_usage.quota_bucket_id, Some(QuotaBucketId::new("deepseek:free_daily")));
    assert!(!ds_usage.cache_write_known);
}

#[tokio::test]
async fn u1_and_u3_quota_bucket_roundtrip_and_anthropic_5m_1h_breakdown() {
    // U1: 请求指定自定义 quota_bucket_id，prepare -> start -> Usage 端到端保留
    let prov = AnthropicProvider::with_transport(
        anthropic_test_config(),
        MockTransport::single_stream(fixture_bytes("anthropic_stream.sse"), 64),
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

    // U3: Anthropic 5m / 1h 分项与 cache_write_known = true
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
    raw.extend_from_slice(&fixture_bytes("anthropic_stream.sse"));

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
async fn s1_cancel_wakes_idle_pending_stream_immediately() {
    let prov = AnthropicProvider::with_transport(
        anthropic_test_config(),
        MockTransport::with_outcomes(vec![MockOutcome::PendingForever]),
    );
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
            chunked_byte_stream(responses.as_bytes().to_vec(), 8),
            harness_providers::ResponsesStreamDecoder::new(quota()),
            CancellationToken::new(),
        ))
        .await,
        collect_model_events(sse_bytes_to_model_stream(
            chunked_byte_stream(chat.as_bytes().to_vec(), 8),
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
async fn s2_premature_eof_errors_and_drops_unconfirmed_tool_calls_across_adapters() {
    // 1. Anthropic: 有未闭合的 tool_use 且缺少 message_stop -> 报 Protocol 错误且不发射 ToolCall
    let ant_incomplete = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_part\",\"name\":\"write\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":1\"}}\n\n"
    );
    let ant_ev = collect_model_events(sse_bytes_to_model_stream(
        chunked_byte_stream(ant_incomplete.as_bytes().to_vec(), 8),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(!ant_ev.iter().any(|r| matches!(r, Ok(ModelEvent::ToolCall { .. }))));
    assert!(matches!(ant_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    // 2. Responses: function_call 无 response.completed -> 报 Protocol 错误且不发射 ToolCall
    let rsp_incomplete = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"p\\\":\"}\n\n"
    );
    let rsp_ev = collect_model_events(sse_bytes_to_model_stream(
        chunked_byte_stream(rsp_incomplete.as_bytes().to_vec(), 8),
        harness_providers::ResponsesStreamDecoder::new(QuotaBucketId::new("openai:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(!rsp_ev.iter().any(|r| matches!(r, Ok(ModelEvent::ToolCall { .. }))));
    assert!(matches!(rsp_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    // 3. Chat Completions: tool_calls 无 [DONE]/finish_reason -> 报 Protocol 错误且不刷新 ToolCall
    let cc_incomplete = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_x\",\"function\":{\"name\":\"grep\",\"arguments\":\"{\\\"q\\\":\"}}]},\"finish_reason\":null}]}\n\n";
    let cc_ev = collect_model_events(sse_bytes_to_model_stream(
        chunked_byte_stream(cc_incomplete.as_bytes().to_vec(), 8),
        harness_providers::ChatCompletionsStreamDecoder::new(QuotaBucketId::new("openai:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(!cc_ev.iter().any(|r| matches!(r, Ok(ModelEvent::ToolCall { .. }))));
    assert!(matches!(cc_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    // 4. edge_unclosed_and_unknown.sse 缺少 message_stop，应按 S2 报 Protocol 错误；
    //    而在有 message_stop 的流末尾附加未知事件与半个 UTF-8 未闭合帧则安全忽略不崩
    let raw_unclosed = fixture_bytes("edge_unclosed_and_unknown.sse");
    let unclosed_ev = collect_model_events(sse_bytes_to_model_stream(
        chunked_byte_stream(raw_unclosed, 3),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    ))
    .await;
    assert!(matches!(unclosed_ev.first(), Some(Ok(ModelEvent::TextDelta { text })) if text == "已完整事件"));
    assert!(matches!(unclosed_ev.last(), Some(Err(ProviderError::Protocol { .. }))));

    let mut closed_with_trailing = b"unknown_field: ignored\n\nevent: future_unknown_event\ndata: {\"type\":\"future_unknown_event\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\ndata: trailing".to_vec();
    closed_with_trailing.extend_from_slice(&[0xE4, 0xB8]);
    let ok_ev: Vec<ModelEvent> = collect_model_events(sse_bytes_to_model_stream(
        chunked_byte_stream(closed_with_trailing, 3),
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
fn sec1_debug_redacts_api_keys_and_auth_headers() {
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
        body: json!({}),
    };
    let spec_dbg = format!("{spec:?}");
    assert!(!spec_dbg.contains(secret));
    assert!(spec_dbg.contains("[REDACTED]"));
    assert!(spec_dbg.contains("2023-06-01"));
}

#[tokio::test(start_paused = true)]
async fn sec2_configurable_stream_idle_timeout_triggers_retryable_transport_error() {
    let stream = sse_bytes_to_model_stream_with_idle_timeout(
        Box::pin(NeverReadyStream),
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

#[test]
fn o1_image_resolver_native_blocks_and_explicit_errors() {
    let img_bytes = b"fake-png-bytes";
    let blob = BlobRef::from_bytes(img_bytes, "image/png");
    let resolver = MapImageResolver::with_blob(&blob, img_bytes);

    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    req.messages = vec![sample_message(
        "img_u1",
        1,
        Role::User,
        vec![Block::Image { blob: blob.clone(), alt_text: Some("fallback text ignored".into()) }],
        true,
        false,
    )];

    // 无 ImageResolver 时，Anthropic / Responses / OpenAI Chat 均必须显式报错，绝不静默降级为文字
    assert!(matches!(
        AnthropicProvider::new(anthropic_test_config()).build_payload(&req),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
    let mut req_oai = req.clone();
    req_oai.provider_id = ProviderId::new("openai");
    req_oai.model_id = "gpt-5".to_owned();
    assert!(matches!(
        ResponsesProvider::new(responses_test_config()).build_payload(&req_oai),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
    assert!(matches!(
        ChatCompletionsProvider::new(openai_chat_test_config()).build_payload(&req_oai),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));

    // 配置 ImageResolver 后各自生成原生 Base64 图像块
    let p_ant = AnthropicProvider::new(anthropic_test_config())
        .with_image_resolver(resolver.clone())
        .build_payload(&req)
        .unwrap();
    assert_eq!(p_ant["messages"][0]["content"][0]["type"], "image");
    assert_eq!(p_ant["messages"][0]["content"][0]["source"]["type"], "base64");

    let p_rsp = ResponsesProvider::new(responses_test_config())
        .with_image_resolver(resolver.clone())
        .build_payload(&req_oai)
        .unwrap();
    assert_eq!(p_rsp["input"][0]["content"][0]["type"], "input_image");

    let p_cc = ChatCompletionsProvider::new(openai_chat_test_config())
        .with_image_resolver(resolver.clone())
        .build_payload(&req_oai)
        .unwrap();
    assert_eq!(p_cc["messages"][1]["content"][0]["type"], "image_url");

    // DeepSeek 方言显式不支持视觉图像
    let mut req_ds = req;
    req_ds.provider_id = ProviderId::new("deepseek");
    req_ds.model_id = "ds4.1f".to_owned();
    assert!(matches!(
        ChatCompletionsProvider::new(deepseek_chat_test_config()).with_image_resolver(resolver).build_payload(&req_ds),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
}

#[tokio::test]
async fn a_response_without_sse_events_is_an_error_that_quotes_the_body_without_credentials() {
    let start = |provider: &dyn RequestProvider, id: &str, model: &str| {
        provider.start(provider.prepare(base_prepared_request(id, model)).unwrap(), CancellationToken::new())
    };
    let key = "sk-test-key-that-must-not-leak";
    for body in [fixture_bytes("edge_empty.sse"), format!("{{\"error\":\"key {key} is not known here\"}}").into_bytes()]
    {
        let transport = || MockTransport::single_stream(body.clone(), 8);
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
    let ok_sse = fixture_bytes("anthropic_stream.sse");
    let cfg = anthropic_test_config();

    let transport_ra = MockTransport::with_outcomes(vec![
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: Some(5_000),
            body: "rate limit".to_owned(),
        })),
        MockOutcome::StreamChunks { bytes: ok_sse.clone(), chunk_size: 64 },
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
    assert_eq!(transport_ra.request_count(), 2);
    assert!(!collect_model_events(stream).await.is_empty());

    let transport_no_ra = MockTransport::with_outcomes(vec![
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: None,
            body: "slow down".to_owned(),
        })),
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: None,
            body: "slow down again".to_owned(),
        })),
        MockOutcome::StreamChunks { bytes: ok_sse, chunk_size: 64 },
    ]);
    let provider_no_ra = AnthropicProvider::with_transport(retry_cfg.clone(), transport_no_ra.clone());
    let t1 = tokio::time::Instant::now();
    let _ = provider_no_ra
        .start(wire.clone(), CancellationToken::new())
        .await
        .expect("429 backoff succeeds on 3rd attempt");
    let elapsed_no_ra = t1.elapsed();
    assert!(elapsed_no_ra >= Duration::from_millis(1_500) && elapsed_no_ra < Duration::from_millis(2_500));
    assert_eq!(transport_no_ra.request_count(), 3);

    let transport_529 = MockTransport::with_outcomes(vec![
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 529,
            retry_after_ms: None,
            body: "overloaded".to_owned(),
        })),
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 529,
            retry_after_ms: None,
            body: "still overloaded".to_owned(),
        })),
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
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
    assert_eq!(transport_529.request_count(), 3);
    assert!(matches!(err_529, ProviderError::Transport { retryable: true, .. }));

    let transport_401 =
        MockTransport::with_outcomes(vec![MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 401,
            retry_after_ms: None,
            body: "invalid key".to_owned(),
        }))]);
    let provider_401 = AnthropicProvider::with_transport(retry_cfg, transport_401.clone());
    let err_401 = match provider_401.start(wire, CancellationToken::new()).await {
        Ok(_) => panic!("expected AuthRequired"),
        Err(err) => err,
    };
    assert_eq!(transport_401.request_count(), 1);
    assert!(matches!(err_401, ProviderError::AuthRequired { .. }));

    let now = UNIX_EPOCH + Duration::from_secs(1_794_764_700);
    assert_eq!(parse_retry_after_ms(Some("3.5"), None, now), Some(3_500));
    assert_eq!(parse_retry_after_ms(Some("10"), Some("1250"), now), Some(1_250));
    assert_eq!(parse_retry_after_ms(Some("Sun, 15 Nov 2026 17:45:07 GMT"), None, now), Some(7_000));
    let _ = SystemTime::now();
}

#[test]
fn capability_table_models_and_channel_cache_ttl() {
    let mut table = CapabilityTable::new(ChannelTtlConfig {
        anthropic_cache_ttl_secs: 300,
        openai_cache_ttl_secs: 300,
        deepseek_cache_ttl_secs: 600,
    });

    for model_id in ["claude-fable-5-2", "claude-opus-5-6", "claude-sonnet-5-6", "claude-haiku-5-5"] {
        let entry = table.get("anthropic", model_id).unwrap();
        assert_eq!(entry.capabilities.cache_ttl_secs, 300);
        assert!(entry.capabilities.supports_explicit_cache_breakpoints);
        assert!(!entry.capabilities.can_strip_thinking_in_window);
        assert!(entry.capabilities.thinking_counts_in_later_input);
    }
    assert!(!table.get("anthropic", "claude-fable-5-2").unwrap().capabilities.lossless_thinking_switch);
    assert!(!table.get("anthropic", "claude-opus-5-6").unwrap().capabilities.lossless_thinking_switch);
    assert!(!table.get("anthropic", "claude-sonnet-5-6").unwrap().capabilities.lossless_thinking_switch);

    let updated = table.set_channel_cache_ttl("anthropic", 3600);
    assert_eq!(updated, 4);
    assert_eq!(table.get("anthropic", "claude-opus-5-6").unwrap().capabilities.cache_ttl_secs, 3600);
    assert_eq!(table.get("deepseek", "ds4.1f").unwrap().capabilities.cache_ttl_secs, 600);
}

#[tokio::test]
async fn cancel_during_retry_backoff_returns_cancelled_immediately() {
    let transport =
        MockTransport::with_outcomes(vec![MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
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

#[test]
fn b3_gpt5_and_gpt5_mini_off_returns_capability_unsupported() {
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

#[test]
fn n1_chat_completions_max_tokens_field_by_dialect() {
    let oai = ChatCompletionsProvider::new(openai_chat_test_config());
    let oai_req = base_prepared_request("openai", "gpt-5");
    let p_oai = oai.build_payload(&oai_req).unwrap();
    assert_eq!(p_oai["max_completion_tokens"], 32_000);
    assert!(p_oai.get("max_tokens").is_none());

    let ds = ChatCompletionsProvider::new(deepseek_chat_test_config());
    let ds_req = base_prepared_request("deepseek", "deepseek-chat");
    let p_ds = ds.build_payload(&ds_req).unwrap();
    assert_eq!(p_ds["max_tokens"], 32_000);
    assert!(p_ds.get("max_completion_tokens").is_none());
}

#[test]
fn n2_anthropic_cache_control_ttl_1h_vs_default_5m() {
    // 默认 300s (5m): cache_control 不带 ttl 字段
    let prov_5m = AnthropicProvider::new(anthropic_test_config());
    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let p_5m = prov_5m.build_payload(&req).unwrap();
    assert_eq!(prov_5m.capabilities().cache_ttl_secs, 300);
    assert_eq!(p_5m["tools"].as_array().unwrap().last().unwrap()["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(p_5m["system"][0]["cache_control"], json!({"type": "ephemeral"}));

    // cache_ttl_secs = 3600 (1h): 所有断点均带 "ttl": "1h"
    let mut cfg_1h = anthropic_test_config();
    cfg_1h.cache_ttl_secs = 3600;
    let prov_1h = AnthropicProvider::new(cfg_1h);
    assert_eq!(prov_1h.capabilities().cache_ttl_secs, 3600);
    let p_1h = prov_1h.build_payload(&req).unwrap();
    let expected_1h = json!({"type": "ephemeral", "ttl": "1h"});
    assert_eq!(p_1h["tools"].as_array().unwrap().last().unwrap()["cache_control"], expected_1h);
    assert_eq!(p_1h["system"][0]["cache_control"], expected_1h);
    let tail = p_1h["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().last().unwrap();
    assert_eq!(tail["cache_control"], expected_1h);
}

#[tokio::test]
async fn n3_base_url_endpoint_joining_supports_root_v1_and_full_url() {
    assert_eq!(
        resolve_v1_endpoint("https://api.openai.com", "chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        resolve_v1_endpoint("https://api.openai.com/v1", "chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        resolve_v1_endpoint("http://127.0.0.1:8317/v1/", "chat/completions"),
        "http://127.0.0.1:8317/v1/chat/completions"
    );
    assert_eq!(
        resolve_v1_endpoint("http://127.0.0.1:8317/v1/chat/completions", "chat/completions"),
        "http://127.0.0.1:8317/v1/chat/completions"
    );

    for (base_url, expected_chat_url, expected_resp_url) in [
        ("https://api.openai.com", "https://api.openai.com/v1/chat/completions", "https://api.openai.com/v1/responses"),
        ("http://127.0.0.1:8317/v1", "http://127.0.0.1:8317/v1/chat/completions", "http://127.0.0.1:8317/v1/responses"),
        (
            "http://127.0.0.1:8317/v1/chat/completions",
            "http://127.0.0.1:8317/v1/chat/completions",
            "http://127.0.0.1:8317/v1/responses",
        ),
    ] {
        let mut chat_cfg = openai_chat_test_config();
        chat_cfg.base_url = base_url.to_owned();
        let chat_transport = MockTransport::single_stream(fixture_bytes("chat_completions_openai.sse"), 64);
        let chat = ChatCompletionsProvider::with_transport(chat_cfg, chat_transport.clone());
        let chat_wire = chat.prepare(base_prepared_request("openai", "gpt-5")).unwrap();
        let _ = chat.start(chat_wire, CancellationToken::new()).await.unwrap();
        assert_eq!(chat_transport.seen_requests.lock().unwrap()[0].url, expected_chat_url);

        let mut resp_cfg = responses_test_config();
        resp_cfg.base_url = if base_url.ends_with("/chat/completions") {
            "http://127.0.0.1:8317/v1/responses".to_owned()
        } else {
            base_url.to_owned()
        };
        let resp_transport = MockTransport::single_stream(fixture_bytes("responses_stream.sse"), 64);
        let resp = ResponsesProvider::with_transport(resp_cfg, resp_transport.clone());
        let resp_wire = resp.prepare(base_prepared_request("openai", "gpt-6-sol")).unwrap();
        let _ = resp.start(resp_wire, CancellationToken::new()).await.unwrap();
        assert_eq!(resp_transport.seen_requests.lock().unwrap()[0].url, expected_resp_url);
    }
}

#[test]
fn deepseek_effort_metadata_and_compatible_wire_protocols() {
    use ThinkingLevel::{High, Low, Max, Medium, Off};
    let caps = harness_providers::catalog::extract_api_model_capabilities(&json!([{
        "id":"deepseek-flash", "effort":{"supported_levels":["low","high","max"],"default_level":"high"}
    }]));
    assert_eq!(caps["deepseek-flash"].supported_thinking_levels, Some(vec![Off, Low, High, Max]));
    assert_eq!(caps["deepseek-flash"].default_thinking, Some(High));
    let table = CapabilityTable::default();
    assert_eq!(
        table.get("deepseek", "deepseek-flash").unwrap().supported_thinking_levels,
        vec![Off, Low, Medium, High, Max]
    );
    let anthropic = AnthropicProvider::new(anthropic_test_config());
    let responses = ResponsesProvider::new(responses_test_config());
    for level in [Off, Low, Medium, High, Max] {
        let mut request = base_prepared_request("ds", "deepseek-flash");
        request.thinking = level;
        let messages = anthropic.build_payload(&request).unwrap();
        let payload = responses.build_payload(&request).unwrap();
        assert_eq!(payload["model"], "deepseek-flash");
        assert!(payload.get("include").is_none());
        if level == Off {
            assert_eq!(messages["thinking"]["type"], "disabled");
            assert_eq!(payload["reasoning"]["effort"], "none");
        } else {
            assert_eq!(messages["thinking"]["type"], "adaptive");
            assert_eq!(messages["output_config"]["effort"], json!(level));
            assert_eq!(payload["reasoning"]["effort"], json!(level));
        }
    }
}

#[tokio::test]
async fn anthropic_compatible_directory_falls_back_without_changing_messages_url() {
    use harness_providers::catalog::{assemble_with_key, inspect_with_key, ProviderConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for (i, path) in ["GET /anthropic/v1/models", "GET /v1/models", "GET /models", "POST /anthropic/v1/messages"]
            .iter()
            .enumerate()
        {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(headers).unwrap();
            assert!(headers.starts_with(&format!("{path} ")));
            assert!(headers.contains("x-api-key: sk-fixture"));
            assert_eq!(headers.contains("authorization: Bearer sk-fixture"), matches!(i, 1 | 2));
            let (status, body) = match i {
                0 | 1 => ("404 Not Found", vec![]),
                2 => ("200 OK", br#"{"object":"list","data":[{"id":"deepseek-flash","context_window":1048576,"max_output_tokens":393216}]}"#.to_vec()),
                _ => {
                    let size: usize = headers.lines().find_map(|s| s.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                    let mut body = vec![0; size];
                    stream.read_exact(&mut body).await.unwrap();
                    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["model"], "deepseek-flash");
                    ("200 OK", fixture_bytes("anthropic_stream.sse"))
                }
            };
            let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            stream.write_all(reply.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        }
    });
    let p = ProviderConfig {
        id: "anthropic".into(),
        kind: "anthropic".into(),
        base_url: format!("http://{addr}/anthropic/"),
        api_key_env: String::new(),
        models: vec![],
        ..Default::default()
    };
    let state =
        inspect_with_key(&p, &harness_types::SystemClock, false, Default::default(), Some("sk-fixture".into())).await;
    assert_eq!(state["models"], json!(["deepseek-flash"]));
    let cap = &state["model_capabilities"]["deepseek-flash"];
    assert_eq!(cap["context_window"], 1_048_576);
    assert_eq!(cap["max_output_tokens"], 393_216);
    assert_eq!(state["conversation_status"], "unverified");
    assert!(!state.to_string().contains("sk-fixture"));
    let provider = assemble_with_key(&p, "sk-fixture".into()).unwrap();
    let wire = provider.prepare(base_prepared_request("anthropic", state["models"][0].as_str().unwrap())).unwrap();
    let stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let events = collect_model_events(stream).await;
    assert!(events.iter().any(|e| matches!(e, Ok(ModelEvent::Finished { .. }))));
    server.await.unwrap();
}

#[tokio::test]
async fn anthropic_discovery_and_messages_share_normalized_endpoints() {
    use harness_providers::catalog::{models_url, ProviderConfig};

    for (base, version_root) in [
        ("https://example.test", "https://example.test/v1"),
        ("https://example.test/v1", "https://example.test/v1"),
        ("https://example.test/v1/", "https://example.test/v1"),
        ("https://example.test/proxy/", "https://example.test/proxy/v1"),
        ("https://example.test/proxy/v1/", "https://example.test/proxy/v1"),
        ("https://example.test/proxy/v1/messages/", "https://example.test/proxy/v1"),
        ("https://example.test/proxy/v1/models", "https://example.test/proxy/v1"),
    ] {
        let catalog = ProviderConfig {
            id: "anthropic".into(),
            kind: "anthropic".into(),
            base_url: base.into(),
            api_key_env: String::new(),
            models: vec![],
            ..Default::default()
        };
        assert_eq!(models_url(&catalog), format!("{version_root}/models"), "{base}");
        let mut config = anthropic_test_config();
        config.base_url = base.into();
        let transport = MockTransport::single_stream(vec![], 1);
        let anthropic = AnthropicProvider::with_transport(config, transport.clone());
        let wire = anthropic.prepare(base_prepared_request("anthropic", "claude-sonnet-5-5")).unwrap();
        let _ = anthropic.start(wire, CancellationToken::new()).await.unwrap();
        assert_eq!(transport.seen_requests.lock().unwrap()[0].url, format!("{version_root}/messages"), "{base}");
    }
}

#[test]
fn d4_native_history_restore_stable_after_soft_reject_and_hint() {
    let provider = AnthropicProvider::new(anthropic_test_config());
    let mut req = base_prepared_request("anthropic", "claude-sonnet-5-5");
    req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "inspect files".into() }], true, false),
        sample_message(
            "a1",
            2,
            Role::Assistant,
            vec![
                Block::Reasoning { text: "step 1".into(), signature: Some("sig-d4-1".into()) },
                Block::ToolUse {
                    call_id: CallId::new("call_soft_1"),
                    name: "run_code".into(),
                    input: json!({"code": "await h.write('x.txt', '1')"}),
                    rationale: None,
                },
            ],
            true,
            false,
        ),
        sample_message(
            "t1",
            3,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("call_soft_1"),
                content: json!({
                    "status": "behavior_soft_reject",
                    "code": "BEHAVIOR_SOFT_REJECT",
                    "rule": "high_context_stall",
                    "message": "soft reject"
                })
                .to_string(),
                is_error: false,
                images: Vec::new(),
                artifact_ref: None,
            }],
            true,
            false,
        ),
        sample_message(
            "a2",
            4,
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: CallId::new("call_hint_2"),
                name: "run_code".into(),
                input: json!({"code": "return await h.read('a.txt')"}),
                rationale: None,
            }],
            true,
            false,
        ),
        sample_message(
            "t2",
            5,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("call_hint_2"),
                content: json!({
                    "ok": true,
                    "value": {"lines": 1},
                    "_harness_hint": {"rule": "micro_hint_only", "phase": "warned", "message": "combine reads"}
                })
                .to_string(),
                is_error: false,
                images: Vec::new(),
                artifact_ref: None,
            }],
            true,
            false,
        ),
        sample_message("a3", 6, Role::Assistant, vec![Block::Text { text: "done".into() }], true, false),
        sample_message("u2", 7, Role::User, vec![Block::Text { text: "continue".into() }], false, false),
    ];

    let p1 = provider.build_payload(&req).unwrap();
    let p2 = provider.build_payload(&req).unwrap();
    assert_eq!(p1["messages"], p2["messages"], "reloaded native history must stay identical");

    let msgs = p1["messages"].as_array().unwrap();
    let mut tool_use_ids = Vec::new();
    let mut tool_result_ids = Vec::new();
    for (idx, msg) in msgs.iter().enumerate() {
        let blocks = msg["content"].as_array().unwrap();
        let uses: Vec<&str> =
            blocks.iter().filter(|b| b["type"] == "tool_use").filter_map(|b| b["id"].as_str()).collect();
        if !uses.is_empty() {
            assert_eq!(msg["role"], "assistant");
            let next_blocks = msgs[idx + 1]["content"].as_array().unwrap();
            assert_eq!(msgs[idx + 1]["role"], "user");
            let next_results: Vec<&str> = next_blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .filter_map(|b| b["tool_use_id"].as_str())
                .collect();
            assert_eq!(uses, next_results, "tool_use/tool_result pairing broken at msg {idx}");
            tool_use_ids.extend(uses.iter().map(|s| (*s).to_owned()));
        }
        for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
            tool_result_ids.push(b["tool_use_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(tool_use_ids, vec!["call_soft_1".to_owned(), "call_hint_2".to_owned()]);
    assert_eq!(tool_result_ids, tool_use_ids, "tool_result must not duplicate or orphan");
}

#[tokio::test]
async fn responses_never_forwards_credentials_echoed_in_split_sse_errors() {
    let bytes = format!("data: {}\n\n", json!({"type":"error","message":DUMMY_TEST_KEY}));
    let transport = MockTransport::single_stream(bytes.into_bytes(), 2);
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
            chunked_byte_stream(raw.as_bytes().to_vec(), 16),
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

/// A peer that accepts the connection and then stops answering must not hold a request forever:
/// neither before the headers nor in the middle of an error body.
#[tokio::test]
async fn p1_transport_gives_up_on_missing_headers_and_on_a_stalled_error_body() {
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
    let spec = || HttpRequestSpec { url: format!("http://{addr}/v1/messages"), headers: Vec::new(), body: json!({}) };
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
fn p5_long_line_in_small_pieces_parses_like_one_push() {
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
        assert!(!parser.has_pending_data());
    }
}

#[tokio::test]
async fn stable_developer_prefix_preserves_literal_guidance_and_history() {
    use harness_types::backend::StableDeveloperPrefix;

    let mut config = responses_test_config();
    config.stable_developer_prefix = true;
    let bytes = fixture_bytes("responses_stream.sse");
    let transport = MockTransport::with_outcomes(vec![
        MockOutcome::StreamChunks { bytes: bytes.clone(), chunk_size: 64 },
        MockOutcome::StreamChunks { bytes, chunk_size: 64 },
    ]);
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
    let captured = transport.seen_requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    let expected_prefix = r#"{"content":[{"text":"保留原文\r\n\n\nCheck evidence.","type":"input_text"}],"role":"developer","type":"message"}"#;
    for (captured, wire) in captured.iter().zip([&first, &second]) {
        assert_eq!(captured.url, "https://api.openai.com/v1/responses");
        assert_eq!(captured.body, wire.payload);
        assert_eq!(serde_json::to_vec(&captured.body["input"][0]).unwrap(), expected_prefix.as_bytes());
        assert!(captured.body.get("prompt_cache_options").is_none());
        let key = captured.body["prompt_cache_key"].as_str().unwrap();
        assert!(key.starts_with("minar-") && key.len() == 38);
        assert_eq!(captured.body["prompt_cache_key"], first.payload["prompt_cache_key"]);
        assert_eq!(captured.body["reasoning"]["effort"], "max");
        assert_eq!(captured.body["reasoning"], legacy.payload["reasoning"]);
        assert_eq!(captured.body["tools"], legacy.payload["tools"]);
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
            MockTransport::with_outcomes(vec![]),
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

fn custom_body_set() -> harness_providers::extra_body::ExtraBody {
    harness_providers::extra_body::ExtraBody::new(
        Some(
            json!({"provider":{"order":["fireworks"],"allow_fallbacks":false},"service_tier":"flex","temperature":0.2,"model":"evil","stream":false,"messages":[],"tools":[],"stream_options":{"include_usage":false}}),
        ),
        [(
            "deepseek/deepseek-v4:floor".to_owned(),
            json!({"provider":{"allow_fallbacks":true,"sort":"price"},"service_tier":"spot"}),
        )]
        .into(),
    )
}

fn usage_debug(events: Vec<Result<ModelEvent, ProviderError>>) -> (String, usize) {
    let events: Vec<ModelEvent> = events.into_iter().map(Result::unwrap).collect();
    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(format!("{usage:?}")),
            _ => None,
        })
        .unwrap();
    (usage, events.len())
}

#[tokio::test]
async fn custom_extra_body_merges_into_chat_payload_and_stream_still_parses() {
    let model = "deepseek/deepseek-v4:floor";
    let mut cfg = openai_chat_test_config();
    cfg.extra_body = custom_body_set();
    let custom = ChatCompletionsProvider::with_transport(
        cfg,
        MockTransport::single_stream(fixture_bytes("chat_completions_openai.sse"), 6),
    );
    let plain = ChatCompletionsProvider::with_transport(
        openai_chat_test_config(),
        MockTransport::single_stream(fixture_bytes("chat_completions_openai.sse"), 6),
    );
    let mut req = base_prepared_request("openai", "gpt-5");
    req.model_id = model.to_owned();
    let wire = custom.prepare(req.clone()).unwrap();
    let p = &wire.payload;
    assert_eq!(p["provider"], json!({"order":["fireworks"],"allow_fallbacks":true,"sort":"price"}));
    assert_eq!(p["service_tier"], "spot");
    assert_eq!(p["temperature"], 0.2);
    assert_eq!(p["model"], model);
    assert_eq!(p["stream"], true);
    assert_eq!(p["stream_options"], json!({"include_usage": true}));
    assert!(p["messages"].as_array().is_some_and(|m| !m.is_empty()));
    assert_eq!(p["reasoning_effort"], "high");
    let events = collect_model_events(custom.start(wire, CancellationToken::new()).await.unwrap()).await;
    let plain_wire = plain.prepare(req).unwrap();
    assert!(plain_wire.payload.get("provider").is_none());
    let plain_events = collect_model_events(plain.start(plain_wire, CancellationToken::new()).await.unwrap()).await;
    assert_eq!(usage_debug(events), usage_debug(plain_events));
}

#[tokio::test]
async fn custom_extra_body_merges_into_responses_payload_and_stream_still_parses() {
    let mut cfg = responses_test_config();
    cfg.extra_body = custom_body_set();
    let custom =
        ResponsesProvider::with_transport(cfg, MockTransport::single_stream(fixture_bytes("responses_stream.sse"), 64));
    let plain = ResponsesProvider::with_transport(
        responses_test_config(),
        MockTransport::single_stream(fixture_bytes("responses_stream.sse"), 64),
    );
    let mut req = base_prepared_request("custom", "gpt-6.3-astra");
    let wire = custom.prepare(req.clone()).unwrap();
    let plain_wire = plain.prepare(req.clone()).unwrap();
    let p = &wire.payload;
    assert_eq!(p["provider"], json!({"order":["fireworks"],"allow_fallbacks":false}));
    assert_eq!(p["service_tier"], "flex");
    assert_eq!(p["model"], "gpt-6.3-astra");
    assert_eq!(p["stream"], true);
    assert_eq!(p["input"], plain_wire.payload["input"]);
    assert_eq!(p["tools"], plain_wire.payload["tools"]);
    // Cache key and reasoning stay harness-derived unless explicitly overridden by the user.
    assert_eq!(p["prompt_cache_key"], plain_wire.payload["prompt_cache_key"]);
    assert_eq!(p["reasoning"], plain_wire.payload["reasoning"]);
    let events = collect_model_events(custom.start(wire, CancellationToken::new()).await.unwrap()).await;
    let plain_events = collect_model_events(plain.start(plain_wire, CancellationToken::new()).await.unwrap()).await;
    assert_eq!(usage_debug(events), usage_debug(plain_events));
    req.model_id = "@preset/dsk".into();
    assert_eq!(custom.build_payload(&req).unwrap()["model"], "@preset/dsk");
}

#[test]
fn custom_extra_body_applies_to_anthropic_payload() {
    let mut cfg = anthropic_test_config();
    cfg.extra_body = custom_body_set();
    let mut req = base_prepared_request("anthropic", "claude-haiku-4-5");
    let base = AnthropicProvider::new(anthropic_test_config()).build_payload(&req).unwrap();
    let p = AnthropicProvider::new(cfg).build_payload(&req).unwrap();
    assert_eq!(p["service_tier"], "flex");
    assert_eq!(p["messages"], base["messages"]);
    assert_eq!(p["model"], "claude-haiku-4-5");
    assert_eq!(p["stream"], true);
    req.model_id = "x".into();
}
