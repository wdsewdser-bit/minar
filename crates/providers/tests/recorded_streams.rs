//! 录制 SSE 流夹具与边界/反例集成测试（W07，零真实网络请求、零真实密钥）。
//! Recorded SSE fixture & edge/negative-case integration tests (W07, zero network, zero real keys).

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_core::Stream;
use harness_providers::anthropic::{
    count_cache_breakpoints, truncate_cache_breakpoints,
};
use harness_providers::{
    parse_retry_after_ms, resolve_quota_bucket, sse_bytes_to_model_stream, AnthropicConfig,
    AnthropicProvider, AnthropicStreamDecoder, BoxFuture, CapabilityTable, ChannelTtlConfig,
    ChatCompletionsConfig, ChatCompletionsProvider, HttpRequestSpec, HttpSseResponse,
    HttpStatusFailure, HttpTransport, HttpTransportError, ModelStream, NormalizedUsage,
    RequestProvider, ResponsesConfig, ResponsesProvider, RetryPolicy, SseEventDecoder, SseParser,
};
use harness_types::features::tool_surface;
use harness_types::{
    Block, CallId, DeviceId, Message, MessageId, ModelEvent, PreparedRequest, Provenance,
    ProviderError, ProviderId, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel,
    Tier, ToolSurfaceMode,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::read(&path).expect("fixture file should exist")
}

fn chunked_byte_stream(
    bytes: Vec<u8>,
    chunk_size: usize,
) -> harness_providers::ByteChunkStream {
    let size = chunk_size.max(1);
    let chunks: Vec<Result<Bytes, ProviderError>> = bytes
        .chunks(size)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    Box::pin(VecStream { items: chunks.into() })
}

struct VecStream {
    items: VecDeque<Result<Bytes, ProviderError>>,
}

impl Stream for VecStream {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.items.pop_front())
    }
}

async fn collect_model_events(
    mut stream: ModelStream,
) -> Vec<Result<ModelEvent, ProviderError>> {
    let mut out = Vec::new();
    while let Some(item) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        out.push(item);
    }
    out
}

enum MockOutcome {
    StreamChunks { bytes: Vec<u8>, chunk_size: usize },
    Error(HttpTransportError),
}

struct MockTransport {
    outcomes: Mutex<VecDeque<MockOutcome>>,
    seen_requests: Mutex<Vec<HttpRequestSpec>>,
}

impl MockTransport {
    fn with_outcomes(outcomes: Vec<MockOutcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into()),
            seen_requests: Mutex::new(Vec::new()),
        })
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
                Some(MockOutcome::StreamChunks { bytes, chunk_size }) => Ok(HttpSseResponse {
                    status: 200,
                    stream: chunked_byte_stream(bytes, chunk_size),
                }),
                Some(MockOutcome::Error(err)) => Err(err),
                None => Err(HttpTransportError::Transport {
                    message: "mock exhausted".to_owned(),
                    retryable: false,
                }),
            }
        })
    }
}

fn sample_message(
    id: &str,
    seq: u64,
    role: Role,
    blocks: Vec<Block>,
    complete: bool,
    is_pinned: bool,
) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: match role {
            Role::User | Role::Tool => Provenance::User {
                device_id: DeviceId::new("dev_local"),
            },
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
            "Layer 3: skeletal base".to_owned(),
        ],
        messages: vec![
            sample_message(
                "m1",
                1,
                Role::User,
                vec![Block::Text {
                    text: "Inspect Cargo.toml".to_owned(),
                }],
                true,
                false,
            ),
            sample_message(
                "m2",
                2,
                Role::Assistant,
                vec![
                    Block::Reasoning {
                        text: "historical thought".to_owned(),
                        signature: Some("sig_hist".to_owned()),
                    },
                    Block::Text {
                        text: "Reading Cargo.toml".to_owned(),
                    },
                ],
                true,
                false,
            ),
            sample_message(
                "m3",
                3,
                Role::User,
                vec![Block::Text {
                    text: "Continue".to_owned(),
                }],
                false,
                false,
            ),
        ],
        tools_schema: tool_surface(ToolSurfaceMode::Compact2),
        max_output_tokens: 32_000,
    }
}

#[tokio::test]
async fn anthropic_recorded_stream_parses_thinking_text_tool_and_usage() {
    let raw = fixture_bytes("anthropic_stream.sse");
    // 故意按 5 字节切分，强制多字节 UTF-8 与 JSON 跨 chunk 拼接
    // Force multi-byte UTF-8 and JSON splitting across 5-byte chunks.
    let transport = MockTransport::single_stream(raw, 5);
    let provider = AnthropicProvider::with_transport(AnthropicConfig::default(), transport.clone());

    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let wire = provider.prepare(req).expect("prepare succeeds");
    let stream = provider
        .start(wire, CancellationToken::new())
        .await
        .expect("stream starts");
    let events: Vec<ModelEvent> = collect_model_events(stream)
        .await
        .into_iter()
        .map(|r| r.expect("no stream error"))
        .collect();

    assert!(events.contains(&ModelEvent::ReasoningDelta {
        text: "先检查边界条件，再调用工具。".to_owned()
    }));
    assert!(events.contains(&ModelEvent::TextDelta {
        text: "中文测试 🚀 café".to_owned()
    }));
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
    assert_eq!(usage.output_tokens, 92);

    let norm = NormalizedUsage::from_token_usage(
        resolve_quota_bucket(&ProviderId::new("anthropic"), "claude-opus-5-5", None, None),
        usage,
    );
    assert_eq!(norm.quota_bucket_id.as_str(), "anthropic:api");
    assert_eq!(norm.to_recorded_value()["in"], 120);
    assert_eq!(norm.to_recorded_value()["cache_read"], 1800);
    assert_eq!(norm.to_recorded_value()["cache_write"], 340);
    assert_eq!(norm.to_recorded_value()["out"], 92);

    assert!(matches!(
        events.last(),
        Some(ModelEvent::Finished {
            finish_reason,
            native_finish_reason: Some(native),
        }) if finish_reason == "tool_calls" && native == "tool_use"
    ));
}

#[tokio::test]
async fn anthropic_cache_breakpoints_inject_four_and_truncate_excess() {
    let provider = AnthropicProvider::new(AnthropicConfig::default());
    let req = base_prepared_request("anthropic", "claude-sonnet-5-5");
    let payload = provider.build_payload(&req).expect("build payload");

    // 标准三明治请求应注入恰好 4 个断点（tools 末、system 末、messages 倒数第 2 与末条）
    // Standard sandwich request injects exactly 4 breakpoints.
    assert_eq!(count_cache_breakpoints(&payload), 4);
    assert!(payload["tools"].as_array().unwrap().last().unwrap().get("cache_control").is_some());
    assert!(payload["system"].as_array().unwrap().last().unwrap().get("cache_control").is_some());

    // 超过 4 个候选断点（多条 is_pinned 消息 + tools + system + 尾部 2 条）必须严格截断到 4
    // >4 candidate breakpoints (multiple pinned messages + tools + system + tail 2) truncate strictly to 4.
    let mut many_pinned_req = req.clone();
    many_pinned_req.messages = vec![
        sample_message("p1", 1, Role::User, vec![Block::Text { text: "pin1".into() }], true, true),
        sample_message("p2", 2, Role::Assistant, vec![Block::Text { text: "pin2".into() }], true, true),
        sample_message("p3", 3, Role::User, vec![Block::Text { text: "pin3".into() }], true, true),
        sample_message("p4", 4, Role::Assistant, vec![Block::Text { text: "pin4".into() }], true, true),
        sample_message("t1", 5, Role::User, vec![Block::Text { text: "tail1".into() }], true, false),
        sample_message("t2", 6, Role::Assistant, vec![Block::Text { text: "tail2".into() }], false, false),
    ];
    let truncated_payload = provider.build_payload(&many_pinned_req).expect("build many pinned");
    assert_eq!(count_cache_breakpoints(&truncated_payload), 4);

    // 直接对含 6 个 cache_control 标记的载荷执行截断，也必须收敛到 4 且保留前缀与尾部
    // Direct truncation on a payload with 6 pre-marked breakpoints reduces strictly to 4.
    let mut manual = json!({
        "tools": [
            {"name": "t1", "cache_control": {"type": "ephemeral"}},
            {"name": "t2", "cache_control": {"type": "ephemeral"}}
        ],
        "system": [
            {"type": "text", "text": "s1", "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "s2", "cache_control": {"type": "ephemeral"}}
        ],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "m1", "cache_control": {"type": "ephemeral"}}]},
            {"role": "assistant", "content": [{"type": "text", "text": "m2", "cache_control": {"type": "ephemeral"}}]}
        ]
    });
    let remaining = truncate_cache_breakpoints(&mut manual, 4);
    assert_eq!(remaining, 4);
    assert_eq!(count_cache_breakpoints(&manual), 4);
    assert!(manual["tools"][1].get("cache_control").is_some());
    assert!(manual["system"][1].get("cache_control").is_some());
    assert!(manual["messages"][0]["content"][0].get("cache_control").is_some());
    assert!(manual["messages"][1]["content"][0].get("cache_control").is_some());
}

#[test]
fn anthropic_thinking_toggle_strips_or_preserves_history_and_clear_thinking() {
    let mut req = base_prepared_request("anthropic", "claude-fable-5-2");
    // 加入一条未封口的当前轮思考消息，验证剥离时仅剥离已封口历史思考
    // Add an incomplete in-turn thinking message: stripping only removes completed history.
    req.messages.push(sample_message(
        "m4",
        4,
        Role::Assistant,
        vec![
            Block::Reasoning {
                text: "active turn thought".to_owned(),
                signature: Some("sig_active".to_owned()),
            },
            Block::Text {
                text: "calling tool".to_owned(),
            },
        ],
        false,
        false,
    ));

    // 状态 1：剥离历史 thinking + 注入 clear_thinking_20251015
    // State 1: strip historical thinking + emit clear_thinking_20251015.
    let mut cfg_strip = AnthropicConfig::default();
    cfg_strip.strip_historical_thinking = true;
    cfg_strip.emit_clear_thinking_edit = true;
    let payload_strip = AnthropicProvider::new(cfg_strip)
        .build_payload(&req)
        .expect("strip payload");

    assert_eq!(
        payload_strip["context_management"]["edits"][0]["type"],
        "clear_thinking_20251015"
    );
    let m2_blocks = payload_strip["messages"][1]["content"].as_array().unwrap();
    assert!(!m2_blocks.iter().any(|b| b["type"] == "thinking"), "completed historical thinking must be stripped");
    let m4_blocks = payload_strip["messages"][3]["content"].as_array().unwrap();
    assert!(m4_blocks.iter().any(|b| b["type"] == "thinking" && b["thinking"] == "active turn thought"));

    // 状态 2：关闭剥离开关 -> 保留历史 thinking 与 signature，且不注入 clear_thinking
    // State 2: keep historical thinking + signature, omit context_management.
    let mut cfg_keep = AnthropicConfig::default();
    cfg_keep.strip_historical_thinking = false;
    let payload_keep = AnthropicProvider::new(cfg_keep)
        .build_payload(&req)
        .expect("keep payload");

    assert!(payload_keep.get("context_management").is_none());
    let m2_keep_blocks = payload_keep["messages"][1]["content"].as_array().unwrap();
    assert!(m2_keep_blocks.iter().any(|b| {
        b["type"] == "thinking"
            && b["thinking"] == "historical thought"
            && b["signature"] == "sig_hist"
    }));
}

#[tokio::test]
async fn responses_recorded_stream_and_prepare_payload() {
    let raw = fixture_bytes("responses_stream.sse");
    let transport = MockTransport::single_stream(raw, 7);
    let provider = ResponsesProvider::with_transport(ResponsesConfig::default(), transport);

    let req = base_prepared_request("openai", "gpt-6-sol");
    let wire = provider.prepare(req).expect("prepare responses");
    assert_eq!(wire.payload["reasoning"]["effort"], "high");
    assert!(wire.payload["instructions"].as_str().unwrap().contains("Layer 1"));

    let stream = provider
        .start(wire, CancellationToken::new())
        .await
        .expect("start responses");
    let events: Vec<ModelEvent> = collect_model_events(stream)
        .await
        .into_iter()
        .map(|r| r.expect("ok"))
        .collect();

    assert!(events.contains(&ModelEvent::ReasoningDelta {
        text: "Plan: inspect cargo config.".to_owned()
    }));
    assert!(events.contains(&ModelEvent::TextDelta {
        text: "🔍".to_owned()
    }));

    let tool_calls: Vec<&ModelEvent> = events
        .iter()
        .filter(|e| matches!(e, ModelEvent::ToolCall { .. }))
        .collect();
    assert_eq!(tool_calls.len(), 1, "output_item.done must not duplicate function_call_arguments.done");
    assert_eq!(
        tool_calls[0],
        &ModelEvent::ToolCall {
            call_id: CallId::new("call_resp_01"),
            name: "read".to_owned(),
            input: json!({ "path": "Cargo.toml" }),
        }
    );

    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .expect("usage");
    // OpenAI 总输入 2500 中包含 2000 cached，规范化后 uncached input = 500
    // OpenAI total input 2500 includes 2000 cached -> normalized uncached input = 500.
    assert_eq!(usage.input_tokens, 500);
    assert_eq!(usage.cache_read_tokens, 2000);
    assert_eq!(usage.cache_write_tokens, 0);
    assert_eq!(usage.output_tokens, 120);
    assert_eq!(usage.reasoning_tokens, Some(45));
}

#[tokio::test]
async fn chat_completions_openai_and_deepseek_recorded_streams_and_free_pool_bucket() {
    // 1. OpenAI Chat Completions
    let raw_oai = fixture_bytes("chat_completions_openai.sse");
    let oai = ChatCompletionsProvider::with_transport(
        ChatCompletionsConfig::openai(),
        MockTransport::single_stream(raw_oai, 6),
    );
    let oai_req = base_prepared_request("openai", "gpt-5");
    let oai_wire = oai.prepare(oai_req).expect("prepare oai");
    assert_eq!(oai_wire.payload["reasoning_effort"], "high");
    let oai_events: Vec<ModelEvent> = collect_model_events(
        oai.start(oai_wire, CancellationToken::new()).await.unwrap(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert!(oai_events.contains(&ModelEvent::ToolCall {
        call_id: CallId::new("call_oai_1"),
        name: "grep".to_owned(),
        input: json!({ "pattern": "fn main" }),
    }));
    let oai_usage = oai_events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(oai_usage.input_tokens, 500);
    assert_eq!(oai_usage.cache_read_tokens, 1000);
    assert_eq!(oai_usage.cache_write_tokens, 0);
    assert_eq!(oai_usage.output_tokens, 60);

    // 2. DeepSeek 免费池 (ds4.1f) + thinking 开关 + quota_bucket
    let raw_ds = fixture_bytes("chat_completions_deepseek.sse");
    let ds = ChatCompletionsProvider::with_transport(
        ChatCompletionsConfig::deepseek(),
        MockTransport::single_stream(raw_ds, 4),
    );
    let mut ds_req = base_prepared_request("deepseek", "ds4.1f");
    ds_req.thinking = ThinkingLevel::Off;
    let ds_wire = ds.prepare(ds_req.clone()).expect("prepare ds off");
    assert_eq!(ds_wire.payload["thinking"]["type"], "disabled");

    ds_req.thinking = ThinkingLevel::Medium;
    let ds_wire_on = ds.prepare(ds_req).expect("prepare ds on");
    assert_eq!(ds_wire_on.payload["thinking"]["type"], "enabled");

    let bucket = resolve_quota_bucket(&ProviderId::new("deepseek"), "ds4.1f", None, None);
    assert_eq!(bucket.as_str(), "deepseek:free_daily");

    let ds_events: Vec<ModelEvent> = collect_model_events(
        ds.start(ds_wire_on, CancellationToken::new()).await.unwrap(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert!(ds_events.contains(&ModelEvent::ReasoningDelta {
        text: "先分析免费池配额。".to_owned()
    }));
    assert!(ds_events.contains(&ModelEvent::TextDelta {
        text: "DeepSeek 回复完成。".to_owned()
    }));
    let ds_usage = ds_events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(ds_usage.input_tokens, 200);
    assert_eq!(ds_usage.cache_read_tokens, 700);
    assert_eq!(ds_usage.cache_write_tokens, 0);
    assert_eq!(ds_usage.output_tokens, 75);
    assert_eq!(ds_usage.reasoning_tokens, Some(30));
}

#[test]
fn sse_split_multibyte_utf8_and_cross_chunk_json_reassembly() {
    // 带 UTF-8 BOM 且逐字节（1-byte）喂入，覆盖所有 3/4 字节 UTF-8 字符与 JSON 跨 chunk 边界
    // Prepend UTF-8 BOM and feed 1 byte at a time so every multi-byte char and JSON splits across chunks.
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
    assert!(decoded.contains(&ModelEvent::TextDelta {
        text: "中文测试 🚀 café".to_owned()
    }));
    assert!(decoded.contains(&ModelEvent::ToolCall {
        call_id: CallId::new("toolu_01"),
        name: "run_code".to_owned(),
        input: json!({ "code": "console.log(42)" }),
    }));
}

#[tokio::test]
async fn edge_empty_stream_returns_clean_empty_model_stream() {
    let empty = fixture_bytes("edge_empty.sse");
    let stream = sse_bytes_to_model_stream(
        chunked_byte_stream(empty, 16),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    );
    let events = collect_model_events(stream).await;
    assert!(events.is_empty(), "empty SSE stream must produce 0 events and no errors");
}

#[tokio::test]
async fn edge_unclosed_event_and_unknown_events_do_not_crash() {
    let raw = fixture_bytes("edge_unclosed_and_unknown.sse");
    // 在末尾追加半个未闭合 UTF-8 字节（0xE4 0xB8），确保未闭合残片在 EOF 时安全丢弃不崩溃
    // Append half a UTF-8 char at EOF inside the unclosed event to ensure safe discard without panic.
    let mut with_half_utf8 = raw;
    with_half_utf8.extend_from_slice(&[0xE4, 0xB8]);

    let stream = sse_bytes_to_model_stream(
        chunked_byte_stream(with_half_utf8, 3),
        AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api")),
        CancellationToken::new(),
    );
    let events: Vec<ModelEvent> = collect_model_events(stream)
        .await
        .into_iter()
        .map(|r| r.expect("unclosed trailing event and unknown event must not error or panic"))
        .collect();

    assert_eq!(
        events,
        vec![ModelEvent::TextDelta {
            text: "已完整事件".to_owned()
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn retry_429_with_and_without_retry_after_and_529_backoff() {
    let ok_sse = fixture_bytes("anthropic_stream.sse");

    // 1. 429 带 retry-after: 5s -> 至少等待 5000ms 后重试成功
    // 1. 429 with retry-after: 5s -> waits >= 5000ms then succeeds.
    let transport_ra = MockTransport::with_outcomes(vec![
        MockOutcome::Error(HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: Some(5_000),
            body: "rate limit".to_owned(),
        })),
        MockOutcome::StreamChunks {
            bytes: ok_sse.clone(),
            chunk_size: 64,
        },
    ]);
    let mut cfg = AnthropicConfig::default();
    cfg.retry_policy = RetryPolicy {
        max_retries: 2,
        initial_backoff_ms: 500,
        max_backoff_ms: 30_000,
        multiplier: 2.0,
    };
    let provider_ra = AnthropicProvider::with_transport(cfg.clone(), transport_ra.clone());
    let wire = provider_ra
        .prepare(base_prepared_request("anthropic", "claude-opus-5-5"))
        .unwrap();

    let t0 = tokio::time::Instant::now();
    let stream = provider_ra
        .start(wire.clone(), CancellationToken::new())
        .await
        .expect("retry with retry-after succeeds");
    let elapsed = t0.elapsed();
    assert!(elapsed >= Duration::from_millis(5_000), "elapsed={elapsed:?}");
    assert_eq!(transport_ra.request_count(), 2);
    assert!(!collect_model_events(stream).await.is_empty());

    // 2. 429 不带 retry-after -> 按指数退避（500ms + 1000ms = 1500ms）重试成功
    // 2. 429 without retry-after -> exponential backoff (500ms + 1000ms = 1500ms).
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
        MockOutcome::StreamChunks {
            bytes: ok_sse.clone(),
            chunk_size: 64,
        },
    ]);
    let provider_no_ra = AnthropicProvider::with_transport(cfg.clone(), transport_no_ra.clone());
    let t1 = tokio::time::Instant::now();
    let _ = provider_no_ra
        .start(wire.clone(), CancellationToken::new())
        .await
        .expect("429 backoff succeeds on 3rd attempt");
    let elapsed_no_ra = t1.elapsed();
    assert!(
        elapsed_no_ra >= Duration::from_millis(1_500) && elapsed_no_ra < Duration::from_millis(2_500),
        "expected ~1500ms backoff, got {elapsed_no_ra:?}"
    );
    assert_eq!(transport_no_ra.request_count(), 3);

    // 3. 529 Anthropic Overloaded 指数退避重试，并在超限后返回可重试 Transport 错误
    // 3. 529 overloaded backs off exponentially and returns retryable Transport once exhausted.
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
    let provider_529 = AnthropicProvider::with_transport(cfg.clone(), transport_529.clone());
    let err_529 = match provider_529.start(wire.clone(), CancellationToken::new()).await {
        Ok(_) => panic!("expected Transport error after exhausting 529 retries"),
        Err(err) => err,
    };
    assert_eq!(transport_529.request_count(), 3);
    assert!(matches!(
        err_529,
        ProviderError::Transport { retryable: true, .. }
    ));

    // 4. 401 鉴权失败不重试，立即返回 AuthRequired
    // 4. 401 AuthRequired is not retried.
    let transport_401 = MockTransport::with_outcomes(vec![MockOutcome::Error(
        HttpTransportError::Status(HttpStatusFailure {
            status: 401,
            retry_after_ms: None,
            body: "invalid key".to_owned(),
        }),
    )]);
    let provider_401 = AnthropicProvider::with_transport(cfg, transport_401.clone());
    let err_401 = match provider_401.start(wire, CancellationToken::new()).await {
        Ok(_) => panic!("expected AuthRequired error"),
        Err(err) => err,
    };
    assert_eq!(transport_401.request_count(), 1);
    assert!(matches!(err_401, ProviderError::AuthRequired { .. }));

    // 5. parse_retry_after_ms 支持秒、毫秒与 IMF-fixdate HTTP 日期
    // 5. parse_retry_after_ms handles seconds, retry-after-ms, and IMF-fixdate.
    let now = UNIX_EPOCH + Duration::from_secs(1_794_764_700); // 2026-11-15T17:45:00Z
    assert_eq!(parse_retry_after_ms(Some("3.5"), None, now), Some(3_500));
    assert_eq!(parse_retry_after_ms(Some("10"), Some("1250"), now), Some(1_250));
    assert_eq!(
        parse_retry_after_ms(Some("Sun, 15 Nov 2026 17:45:07 GMT"), None, now),
        Some(7_000)
    );
    let _ = SystemTime::now();
}

#[test]
fn capability_table_models_and_channel_cache_ttl() {
    let mut table = CapabilityTable::new(ChannelTtlConfig {
        anthropic_cache_ttl_secs: 300,
        openai_cache_ttl_secs: 300,
        deepseek_cache_ttl_secs: 600,
    });

    for model_id in [
        "claude-fable-5-2",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
    ] {
        let entry = table
            .get("anthropic", model_id)
            .expect("Anthropic model registered");
        assert_eq!(entry.capabilities.cache_ttl_secs, 300);
        assert!(entry.capabilities.supports_explicit_cache_breakpoints);
        assert!(entry.capabilities.can_strip_thinking_in_window);
    }

    // Opus / Fable 切思考能力按 false 处理（未验证）
    // Opus and Fable lossless_thinking_switch must be false (unverified).
    assert!(!table.get("anthropic", "claude-fable-5-2").unwrap().capabilities.lossless_thinking_switch);
    assert!(!table.get("anthropic", "claude-opus-5-5").unwrap().capabilities.lossless_thinking_switch);

    // cache_ttl_secs 为每通道属性，可按通道配置更新
    // cache_ttl_secs is configurable per channel.
    let updated = table.set_channel_cache_ttl("anthropic", 3600);
    assert_eq!(updated, 4);
    assert_eq!(
        table.get("anthropic", "claude-opus-5-5").unwrap().capabilities.cache_ttl_secs,
        3600
    );
    assert_eq!(
        table.get("deepseek", "ds4.1f").unwrap().capabilities.cache_ttl_secs,
        600
    );
}

#[tokio::test]
async fn edge_empty_stream_and_cancel_during_retry() {
    // Responses 与 ChatCompletions 空流均不报错不崩溃
    // Empty streams on Responses and ChatCompletions emit zero items and no errors.
    let empty = fixture_bytes("edge_empty.sse");
    let resp_stream = sse_bytes_to_model_stream(
        chunked_byte_stream(empty.clone(), 8),
        harness_providers::ResponsesStreamDecoder::new(QuotaBucketId::new("openai:api")),
        CancellationToken::new(),
    );
    assert!(collect_model_events(resp_stream).await.is_empty());

    let chat_stream = sse_bytes_to_model_stream(
        chunked_byte_stream(empty, 8),
        harness_providers::ChatCompletionsStreamDecoder::new(QuotaBucketId::new("deepseek:free_daily")),
        CancellationToken::new(),
    );
    assert!(collect_model_events(chat_stream).await.is_empty());

    // 429 退避期间触发取消 -> 立即返回 ProviderError::Cancelled
    // Cancelling during 429 retry backoff immediately yields ProviderError::Cancelled.
    let transport = MockTransport::with_outcomes(vec![MockOutcome::Error(
        HttpTransportError::Status(HttpStatusFailure {
            status: 429,
            retry_after_ms: Some(60_000),
            body: "long wait".to_owned(),
        }),
    )]);
    let mut cfg = AnthropicConfig::default();
    cfg.cache_ttl_secs = 900;
    let provider = AnthropicProvider::with_transport(cfg, transport);
    assert_eq!(provider.capabilities().cache_ttl_secs, 900);
    assert!(!provider.capabilities().lossless_thinking_switch);

    let wire = provider
        .prepare(base_prepared_request("anthropic", "claude-opus-5-5"))
        .unwrap();
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel_clone.cancel();
    });
    let err = match provider.start(wire, cancel).await {
        Ok(_) => panic!("expected Cancelled error"),
        Err(err) => err,
    };
    assert_eq!(err, ProviderError::Cancelled);
}
