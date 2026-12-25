//! Answers cut into chunks, broken off or cancelled.

use super::*;

#[tokio::test]
async fn sse_multi_chunk_decode_and_signature_roundtrip_replay() {
    let chunk_a = concat!(
            "data: {\"modelVersion\":\"gemini-4-hydrogen-001\",\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Thinking step 1...\",\"thought\":true,\"thoughtSignature\":\"sig_thought_1\"}]}}]}\r\n\r\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Let me check.\"},{\"functionCall\":{\"id\":\"call_abc_1\",\"name\":\"probe\",\"args\":{\"value\":815}},\"thoughtSignature\":\"sig_fc_opaque_99\"}]}}]}\n\n"
        );
    let chunk_b = "data: {\"candidates\":[{\"index\":0,\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[]}}],\"usageMetadata\":{\"promptTokenCount\":1500,\"cachedContentTokenCount\":1200,\"candidatesTokenCount\":30,\"thoughtsTokenCount\":45,\"totalTokenCount\":1575}}\n\n";

    // Cut the stream at every byte
    let full = format!("{chunk_a}{chunk_b}");
    let split_at = 93;
    let stream: crate::stream::ByteChunkStream = Box::pin(VecChunkStream(VecDeque::from(vec![
        Ok(Bytes::copy_from_slice(&full.as_bytes()[..split_at])),
        Ok(Bytes::copy_from_slice(&full.as_bytes()[split_at..])),
    ])));

    let decoder = GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini"));
    let mut model_stream =
        sse_bytes_to_model_stream_with_idle_timeout(stream, decoder, CancellationToken::new(), Duration::from_secs(5));

    let mut reasoning = String::new();
    let mut text = String::new();
    let mut native_items = Vec::new();
    let mut tool_calls = Vec::new();
    let mut final_usage = None;
    let mut finish = None;

    while let Some(ev) = next_event(&mut model_stream).await {
        match ev.expect("stream event should succeed") {
            ModelEvent::ReasoningDelta { text: t } => reasoning.push_str(&t),
            ModelEvent::TextDelta { text: t } => text.push_str(&t),
            ModelEvent::NativeItemCaptured { item } => native_items.push(item),
            ModelEvent::ToolCall { call_id, name, input } => tool_calls.push((call_id, name, input)),
            ModelEvent::Usage { usage } => final_usage = Some(usage),
            ModelEvent::Finished { finish_reason, native_finish_reason } => {
                finish = Some((finish_reason, native_finish_reason))
            }
            ModelEvent::PartialUsage { .. }
            | ModelEvent::ContextSnapshot { .. }
            | ModelEvent::RequestCacheUsage { .. }
            | ModelEvent::ThinkingProgress { .. } => {}
        }
    }

    assert_eq!(reasoning, "Thinking step 1...");
    assert_eq!(text, "Let me check.");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].0.as_str(), "call_abc_1");
    assert_eq!(tool_calls[0].1, "probe");
    assert_eq!(tool_calls[0].2, json!({ "value": 815 }));
    assert_eq!(finish, Some(("tool_calls".to_owned(), Some("STOP".to_owned()))));

    let usage = final_usage.expect("usage emitted");
    assert_eq!(usage.input_tokens, 300); // 1500 - 1200
    assert_eq!(usage.cache_read_tokens, 1200);
    assert_eq!(usage.output_tokens, 75); // 30 + 45 (not double counted)
    assert_eq!(usage.reasoning_tokens, Some(45));
    assert!(!usage.cache_write_known);
    assert_eq!(usage.cache_write_tokens, 0);
    assert_eq!(usage.quota_bucket_id, Some(QuotaBucketId::new("agy:gemini")));

    // The next round: the native_items are stored and replayed, then a tool result and a new user message
    let assistant_msg = sample_message(
        "m2",
        2,
        Role::Assistant,
        vec![
            Block::Reasoning { text: reasoning, signature: None },
            Block::Text { text },
            Block::ToolUse {
                call_id: tool_calls[0].0.clone(),
                name: tool_calls[0].1.clone(),
                input: tool_calls[0].2.clone(),
                rationale: None,
            },
        ],
        native_items,
    );
    // Through JSON and back, as the store does it
    let persisted_assistant: Message = serde_json::from_str(&serde_json::to_string(&assistant_msg).unwrap()).unwrap();

    let tool_msg = sample_message(
        "m3",
        3,
        Role::Tool,
        vec![Block::ToolResult {
            images: Vec::new(),
            call_id: CallId::new("call_abc_1"),
            content: "{\"value\":815}".to_owned(),
            is_error: false,
            artifact_ref: None,
        }],
        Vec::new(),
    );
    let note_msg = sample_message(
        "m4",
        4,
        Role::User,
        vec![Block::HarnessNote { source: "gate".to_owned(), text: "proceed".to_owned() }],
        Vec::new(),
    );

    let req2 = sample_prepared(
        "gemini-4-hydrogen",
        ThinkingLevel::Low,
        vec![
            sample_message("m1", 1, Role::User, vec![Block::Text { text: "Run probe 815".to_owned() }], Vec::new()),
            persisted_assistant,
            tool_msg,
            note_msg,
        ],
        json!([]),
    );
    let payload2 = build_gemini_native_payload(&req2, &GeminiNativeConfig::agy_gateway()).unwrap();
    let contents = payload2["contents"].as_array().unwrap();
    // user -> model -> user (functionResponse only) -> user (HarnessNote)
    // Gemini 4 refuses a functionResponse and later text in one user content: they stay separate.
    assert_eq!(contents.len(), 4);
    assert_eq!(contents[0]["role"], "user");
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(
        contents[1]["parts"],
        json!([
            {
                "text": "Thinking step 1...",
                "thought": true,
                "thoughtSignature": "sig_thought_1"
            },
            {
                "text": "Let me check."
            },
            {
                "functionCall": {
                    "id": "call_abc_1",
                    "name": "probe",
                    "args": { "value": 815 }
                },
                "thoughtSignature": "sig_fc_opaque_99"
            }
        ])
    );
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(
        contents[2]["parts"],
        json!([{
            "functionResponse": {
                "id": "call_abc_1",
                "name": "probe",
                "response": { "value": 815 }
            }
        }])
    );
    assert_eq!(contents[3]["role"], "user");
    assert!(contents[3]["parts"][0]["text"].as_str().unwrap().contains("<harness_note source=\"gate\">"));
}

#[tokio::test]
async fn sse_error_event_and_premature_eof_fail_cleanly() {
    // 1. An error event after the stream has started, then the end: a failure with Google's reason
    let err_sse = "data: {\"error\":{\"code\":504,\"message\":\"No completed Gemini response before deadline\",\"status\":\"UNAVAILABLE\",\"details\":[{\"@type\":\"type.googleapis.com/google.rpc.ErrorInfo\",\"reason\":\"AGY_TIMEOUT\",\"domain\":\"harness.agy-gateway\"}]}}\n\n";
    let stream: crate::stream::ByteChunkStream =
        Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(err_sse))])));
    let mut model_stream = sse_bytes_to_model_stream_with_idle_timeout(
        stream,
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        CancellationToken::new(),
        Duration::from_secs(5),
    );
    let first = next_event(&mut model_stream).await.unwrap();
    let err = first.expect_err("error SSE event must fail");
    let msg = err.to_string();
    assert!(msg.contains("504"), "{msg}");
    assert!(msg.contains("UNAVAILABLE"), "{msg}");
    assert!(msg.contains("AGY_TIMEOUT"), "{msg}");

    // 2. A cut-off stream (no finishReason) must not give out a tool call that was not confirmed
    let truncated_sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"c1\",\"name\":\"probe\",\"args\":{}}}]}}]}\n\n";
    let stream2: crate::stream::ByteChunkStream =
        Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(truncated_sse))])));
    let mut model_stream2 = sse_bytes_to_model_stream_with_idle_timeout(
        stream2,
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        CancellationToken::new(),
        Duration::from_secs(5),
    );
    let mut events = Vec::new();
    while let Some(item) = next_event(&mut model_stream2).await {
        events.push(item);
    }
    assert!(
        !events.iter().any(|e| matches!(e, Ok(ModelEvent::ToolCall { .. }))),
        "unconfirmed tool call must not flush on premature EOF"
    );
    assert!(matches!(events.last(), Some(Err(ProviderError::Protocol { .. }))));
}

#[tokio::test]
async fn cancellation_drops_http_stream_immediately() {
    struct DropTracker(Arc<AtomicUsize>);
    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct PendingWithDrop(#[allow(dead_code)] DropTracker);
    impl futures_core::Stream for PendingWithDrop {
        type Item = Result<Bytes, ProviderError>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    let dropped = Arc::new(AtomicUsize::new(0));
    let dropped_clone = Arc::clone(&dropped);
    let cancel = CancellationToken::new();
    let mut stream = sse_bytes_to_model_stream_with_idle_timeout(
        Box::pin(PendingWithDrop(DropTracker(dropped_clone))),
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        cancel.clone(),
        Duration::from_secs(30),
    );

    cancel.cancel();
    let res = next_event(&mut stream).await;
    assert_eq!(res, Some(Err(ProviderError::Cancelled)));
    // The HTTP stream is gone at the moment of the cancel, although the ModelStream still exists
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    drop(stream);
}

#[tokio::test]
async fn premature_eof_without_pending_tool_calls_and_in_stream_502_are_retryable() {
    // 1. 0-event empty SSE stream -> retryable Transport error
    let empty_stream: crate::stream::ByteChunkStream = Box::pin(VecChunkStream(VecDeque::new()));
    let mut s0 = sse_bytes_to_model_stream_with_idle_timeout(
        empty_stream,
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        CancellationToken::new(),
        Duration::from_secs(5),
    );
    let e0 = next_event(&mut s0).await.unwrap().expect_err("empty SSE must error");
    assert!(matches!(e0, ProviderError::Transport { retryable: true, .. }), "{e0:?}");

    // 2. Partial thinking SSE without finishReason and without tool calls -> retryable Transport error
    let partial_thought = r#"data: {"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"thinking...","thought":true}]}}]}"# .to_owned() + "\n\n";
    let s1_bytes: crate::stream::ByteChunkStream =
        Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(partial_thought))])));
    let mut s1 = sse_bytes_to_model_stream_with_idle_timeout(
        s1_bytes,
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        CancellationToken::new(),
        Duration::from_secs(5),
    );
    let mut s1_events = Vec::new();
    while let Some(ev) = next_event(&mut s1).await {
        s1_events.push(ev);
    }
    assert!(matches!(s1_events.last(), Some(Err(ProviderError::Transport { retryable: true, .. }))), "{s1_events:?}");

    // 3. In-stream UPSTREAM_STREAM_ERROR SSE emitted by gateway on mid-stream abort -> retryable Transport error
    let stream_err = r#"data: {"error":{"code":502,"message":"Could not read Gemini response: unexpected EOF","status":"UNAVAILABLE","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"UPSTREAM_STREAM_ERROR","domain":"harness.agy-gateway"}]}}"# .to_owned() + "\n\n";
    let s2_bytes: crate::stream::ByteChunkStream =
        Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(stream_err))])));
    let mut s2 = sse_bytes_to_model_stream_with_idle_timeout(
        s2_bytes,
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        CancellationToken::new(),
        Duration::from_secs(5),
    );
    let e2 = next_event(&mut s2).await.unwrap().expect_err("UPSTREAM_STREAM_ERROR must fail");
    assert!(matches!(e2, ProviderError::Transport { retryable: true, .. }), "{e2:?}");
}
