//! A new server process takes over a running answer without losing or repeating a byte.

use super::*;

#[tokio::test]
async fn mid_stream_fence_replays_straddling_sse_chunk_without_loss_or_duplication() {
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, ProviderError>>(16);
    let chunk_rx = Arc::new(Mutex::new(Some(chunk_rx)));
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let rx = chunk_rx.lock().unwrap().take().expect("single post");
            Box::pin(async move {
                let body: ByteChunkStream = Box::pin(ChannelBytes(rx));
                Ok(HttpSseResponse { status: 200, stream: body })
            })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let tracker = Arc::new(NativeStreamTracker::new());
    let ctx = NativeStreamContext {
        session_id: "ses_1".into(),
        run_id: "run_1".into(),
        client: hub.clone(),
        tracker: tracker.clone(),
        agy_gen_id: None,
    };
    let mut old_stream = open_keeper_model_stream(
        ctx.clone(),
        NativeRequest {
            timeouts: idle_after(30),
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://example.invalid/stream".into(),
                    headers: vec![],
                    body: RequestBody::new(&json!({})),
                },
                NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
            )
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // Send first complete SSE event + HALF of a second SSE event before fencing!
    let part1 = br#"data: {"candidates":[{"content":{"parts":[{"text":"Hello "}]}}]}

data: {"candidates":[{"content":{"parts":[{"text":"wor"#;
    chunk_tx.send(Ok(Bytes::from_static(part1))).await.unwrap();

    let mut collected_text = String::new();
    match next_ev(&mut old_stream).await.unwrap().unwrap() {
        ModelEvent::TextDelta { text } => collected_text.push_str(&text),
        other => panic!("expected TextDelta, got {other:?}"),
    }
    assert_eq!(collected_text, "Hello ");

    // Fence while second SSE event is half-transmitted!
    assert!(tracker.fence_session("ses_1", 42).await.unwrap());
    let handoff: NativeStreamHandoff = match next_ev(&mut old_stream).await.unwrap().unwrap() {
        ModelEvent::NativeItemCaptured { item } => {
            assert_eq!(item.backend, NATIVE_KEEPER_BACKEND);
            assert_eq!(item.kind, KEEPER_FENCE_KIND);
            assert_eq!(item.payload["deploy_id"], 42);
            serde_json::from_value(item.payload["native"].clone()).unwrap()
        }
        other => panic!("expected fence event, got {other:?}"),
    };
    assert!(handoff.head_received);
    assert!(handoff.retry_spec.is_some(), "without output the answer can still start over, within the same budget");
    assert_eq!(handoff.cut_offset, part1.len() as u64);

    // Upstream keeps streaming during brain switch!
    let part2 = br#"ld!"}],"role":"model"},"finishReason":"STOP"}]}

"#;
    chunk_tx.send(Ok(Bytes::from_static(part2))).await.unwrap();
    drop(chunk_tx);

    // Preserve and drop old stream (simulates old brain detach).
    assert!(tracker.preserve_session("ses_1"));
    drop(old_stream);

    // New brain resumes from handoff with a fresh tracker & decoder!
    let new_tracker = Arc::new(NativeStreamTracker::new());
    let new_ctx = NativeStreamContext {
        session_id: "ses_1".into(),
        run_id: "run_1".into(),
        client: hub.clone(),
        tracker: new_tracker,
        agy_gen_id: None,
    };
    let mut new_stream = resume_keeper_model_stream(new_ctx, handoff, None, CancellationToken::new()).await.unwrap();

    let mut saw_finished = false;
    while let Some(item) = next_ev(&mut new_stream).await {
        match item.unwrap() {
            ModelEvent::TextDelta { text } => collected_text.push_str(&text),
            ModelEvent::Finished { finish_reason, .. } => {
                assert_eq!(finish_reason, "stop");
                saw_finished = true;
            }
            _ => {}
        }
    }
    assert_eq!(collected_text, "Hello world!");
    assert!(saw_finished);
}

#[tokio::test]
async fn fence_while_awaiting_headers_survives_handoff_and_delivers_on_new_brain() {
    let (head_tx, head_rx) = oneshot::channel::<()>();
    let head_rx = Arc::new(Mutex::new(Some(head_rx)));
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let rx = head_rx.lock().unwrap().take().expect("single post");
            Box::pin(async move {
                let _ = rx.await;
                let (tx, body_rx) = mpsc::channel(4);
                tx.send(Ok(Bytes::from_static(
                    br#"data: {"candidates":[{"content":{"parts":[{"text":"after-ttft"}]},"finishReason":"STOP"}]}

"#,
                )))
                .await
                .unwrap();
                drop(tx);
                Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(body_rx)) })
            })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let tracker = Arc::new(NativeStreamTracker::new());
    let mut old_stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_ttft".into(),
            run_id: "run_ttft".into(),
            client: hub.clone(),
            tracker: tracker.clone(),
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(30),
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://example.invalid/stream".into(),
                    headers: vec![],
                    body: RequestBody::new(&json!({})),
                },
                NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
            )
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // Fence BEFORE response headers arrive!
    assert!(tracker.fence_session("ses_ttft", 77).await.unwrap());
    let handoff: NativeStreamHandoff = match next_ev(&mut old_stream).await.unwrap().unwrap() {
        ModelEvent::NativeItemCaptured { item } => serde_json::from_value(item.payload["native"].clone()).unwrap(),
        other => panic!("expected fence event, got {other:?}"),
    };
    assert!(!handoff.head_received);
    assert_eq!(handoff.cut_offset, 0);

    assert!(tracker.preserve_session("ses_ttft"));
    drop(old_stream);

    let mut new_stream = resume_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_ttft".into(),
            run_id: "run_ttft".into(),
            client: hub.clone(),
            tracker: Arc::new(NativeStreamTracker::new()),
            agy_gen_id: None,
        },
        handoff,
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // Now upstream finally sends headers & body while new brain is attached!
    let _ = head_tx.send(());

    let mut text = String::new();
    while let Some(item) = next_ev(&mut new_stream).await {
        if let ModelEvent::TextDelta { text: t } = item.unwrap() {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "after-ttft");
}

#[tokio::test]
async fn fence_abort_resumes_old_stream_without_dropping_bytes() {
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, ProviderError>>(8);
    let chunk_rx = Arc::new(Mutex::new(Some(chunk_rx)));
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let rx = chunk_rx.lock().unwrap().take().expect("single post");
            Box::pin(async move { Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) }) })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let tracker = Arc::new(NativeStreamTracker::new());
    let mut stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_abort".into(),
            run_id: "run_abort".into(),
            client: hub.clone(),
            tracker: tracker.clone(),
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(30),
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://example.invalid/stream".into(),
                    headers: vec![],
                    body: RequestBody::new(&json!({})),
                },
                NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
            )
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();

    chunk_tx
        .send(Ok(Bytes::from_static(
            br#"data: {"candidates":[{"content":{"parts":[{"text":"A"}]}}]}

"#,
        )))
        .await
        .unwrap();
    let mut text = String::new();
    if let ModelEvent::TextDelta { text: t } = next_ev(&mut stream).await.unwrap().unwrap() {
        text.push_str(&t);
    }

    assert!(tracker.fence_session("ses_abort", 99).await.unwrap());
    let _fence = next_ev(&mut stream).await.unwrap().unwrap();

    // Chunks arrive while fenced, then deploy aborts and resumes!
    chunk_tx
        .send(Ok(Bytes::from_static(
            br#"data: {"candidates":[{"content":{"parts":[{"text":"B"}]},"finishReason":"STOP"}]}

"#,
        )))
        .await
        .unwrap();
    drop(chunk_tx);
    tracker.resume_all(99).await;

    while let Some(item) = next_ev(&mut stream).await {
        if let ModelEvent::TextDelta { text: t } = item.unwrap() {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "AB");
}
