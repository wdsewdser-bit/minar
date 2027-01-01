//! Which failures are sent again, how often, and what the user sees meanwhile.

use super::*;

#[tokio::test]
async fn head_error_retry_reopens_stream_after_terminal_delivery() {
    let attempts = Arc::new(AtomicU64::new(0));
    let attempts_cb = Arc::clone(&attempts);
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let n = attempts_cb.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    return Err(HttpTransportError::Status(HttpStatusFailure {
                        status: 502,
                        retry_after_ms: None,
                        body: r#"{"error":{"code":502,"message":"upstream HTTP 502: EOF","status":"UNAVAILABLE"}}"#
                            .into(),
                    }));
                }
                if n == 1 {
                    return Err(HttpTransportError::Status(HttpStatusFailure {
                            status: 502,
                            retry_after_ms: None,
                            body: r#"{"error":{"code":502,"message":"upstream HTTP 502: net/http: timeout awaiting response headers","status":"UNAVAILABLE"}}"#.into(),
                        }));
                }
                let (tx, rx) = mpsc::channel(4);
                tx.send(Ok(Bytes::from_static(
                    br#"data: {"candidates":[{"content":{"parts":[{"text":"recovered!"}]},"finishReason":"STOP"}]}

"#,
                )))
                .await
                .unwrap();
                drop(tx);
                Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
            })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let tracker = Arc::new(NativeStreamTracker::new());
    let notices = Arc::new(Mutex::new(Vec::<RetryNotice>::new()));
    let notices_cb = Arc::clone(&notices);
    let mut stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_reopen".into(),
            run_id: "run_reopen".into(),
            client: hub.clone(),
            tracker,
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(330),
            retry_policy: RetryPolicy {
                max_retries: 5,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            retry_observer: Some(Arc::new(move |n| notices_cb.lock().unwrap().push(n))),
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse".into(),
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

    let mut text = String::new();
    while let Some(item) = next_ev(&mut stream).await {
        if let ModelEvent::TextDelta { text: t } = item.unwrap() {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "recovered!");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(notices.lock().unwrap().len(), 2);
    drop(stream);
    tokio::task::yield_now().await;
    assert_eq!(hub.active_count(), 0);
}

#[tokio::test]
async fn pre_output_mid_stream_error_and_premature_eof_retry_transparently() {
    let attempts = Arc::new(AtomicU64::new(0));
    let attempts_cb = Arc::clone(&attempts);
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let n = attempts_cb.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let (tx, rx) = mpsc::channel(4);
                match n {
                    0 => {
                        // 200 OK followed by empty premature EOF (0 events emitted)
                        drop(tx);
                    }
                    1 => {
                        // 200 OK followed by in-stream UPSTREAM_STREAM_ERROR JSON event
                        tx.send(Ok(Bytes::from_static(
                                br#"data: {"error":{"code":502,"message":"Could not read Gemini response: unexpected EOF","status":"UNAVAILABLE","details":[{"reason":"UPSTREAM_STREAM_ERROR"}]}}

"#,
                            )))
                            .await
                            .unwrap();
                        drop(tx);
                    }
                    _ => {
                        tx.send(Ok(Bytes::from_static(
                            br#"data: {"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]}

"#,
                        )))
                        .await
                        .unwrap();
                        drop(tx);
                    }
                }
                Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
            })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let mut stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_pre_out".into(),
            run_id: "run_pre_out".into(),
            client: hub,
            tracker: Arc::new(NativeStreamTracker::new()),
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(30),
            retry_policy: RetryPolicy {
                max_retries: 4,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://127.0.0.1:8790/stream".into(),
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

    let mut text = String::new();
    while let Some(item) = next_ev(&mut stream).await {
        if let ModelEvent::TextDelta { text: t } = item.unwrap() {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "hello");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn post_output_mid_stream_error_does_not_retry() {
    let attempts = Arc::new(AtomicU64::new(0));
    let attempts_cb = Arc::clone(&attempts);
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            attempts_cb.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let (tx, rx) = mpsc::channel(4);
                tx.send(Ok(Bytes::from_static(
                    br#"data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}

"#,
                )))
                .await
                .unwrap();
                tx.send(Err(ProviderError::Transport { message: "socket reset mid-stream".into(), retryable: true }))
                    .await
                    .unwrap();
                drop(tx);
                Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
            })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let mut stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_post_out".into(),
            run_id: "run_post_out".into(),
            client: hub,
            tracker: Arc::new(NativeStreamTracker::new()),
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(30),
            retry_policy: RetryPolicy {
                max_retries: 4,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://127.0.0.1:8790/stream".into(),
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

    match next_ev(&mut stream).await.unwrap().unwrap() {
        ModelEvent::TextDelta { text } => assert_eq!(text, "partial"),
        other => panic!("expected partial text, got {other:?}"),
    }
    let err = next_ev(&mut stream).await.unwrap().unwrap_err();
    assert!(matches!(err, ProviderError::Transport { retryable: true, .. }), "{err:?}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1, "must not silently retry after emitting output");
}

async fn collect_with_retries(
    transport: Arc<dyn HttpTransport>,
    decoder: NativeDecoderSpec,
    max_retries: u32,
) -> (Vec<Result<ModelEvent, ProviderError>>, Vec<RetryNotice>) {
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&notices);
    let mut stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_overload".into(),
            run_id: "run_overload".into(),
            client: Arc::new(HttpStreamHub::with_transport(transport)),
            tracker: Arc::new(NativeStreamTracker::new()),
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(30),
            retry_policy: RetryPolicy {
                max_retries,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            retry_observer: Some(Arc::new(move |notice| seen.lock().unwrap().push(notice))),
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "https://upstream.test/v1".into(),
                    headers: vec![],
                    body: RequestBody::new(&json!({})),
                },
                decoder,
            )
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut events = Vec::new();
    while let Some(event) = next_ev(&mut stream).await {
        events.push(event);
    }
    let notices = notices.lock().unwrap().clone();
    (events, notices)
}

fn sse(event: Value) -> String {
    format!("data: {event}\n\n")
}

fn text_of(events: &[Result<ModelEvent, ProviderError>]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ModelEvent::TextDelta { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// (decoder, leading metadata, text, overload, normal end)
fn overload_scripts() -> Vec<(NativeDecoderSpec, String, String, String, String)> {
    vec![
        (
            NativeDecoderSpec::Anthropic { quota_bucket_id: "anthropic:test".into() },
            sse(json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 7}}})),
            sse(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "hello"}})),
            sse(json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}})),
            sse(json!({"type": "content_block_stop", "index": 0}))
                + &sse(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}))
                + &sse(json!({"type": "message_stop"})),
        ),
        (
            NativeDecoderSpec::Responses { quota_bucket_id: "openai:test".into(), read_openai_cache_writes: false },
            sse(json!({"type": "response.created", "response": {"id": "r", "service_tier": "default"}})),
            sse(json!({"type": "response.output_text.delta", "delta": "hello"})),
            sse(json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "busy"}}})),
            sse(json!({"type": "response.completed", "response": {"id": "r", "status": "completed"}})),
        ),
        (
            NativeDecoderSpec::ChatCompletions { quota_bucket_id: "chat:test".into() },
            sse(json!({"choices": [], "usage": {"prompt_tokens": 7}})),
            sse(json!({"choices": [{"index": 0, "delta": {"content": "hello"}}]})),
            sse(json!({"error": {"code": 503, "message": "busy"}})),
            sse(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})) + "data: [DONE]\n\n",
        ),
    ]
}

#[tokio::test]
async fn in_stream_overload_before_output_is_retried() {
    for (decoder, metadata, text, overload, end) in overload_scripts() {
        let (attempts, transport) = scripted_bodies(vec![vec![metadata.clone(), overload], vec![metadata, text, end]]);
        let (events, notices) = collect_with_retries(transport, decoder, 4).await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert_eq!(text_of(&events), "hello");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(notices.len(), 1);
    }
}

#[tokio::test]
async fn in_stream_overload_after_output_is_not_replayed() {
    for (decoder, metadata, text, overload, _) in overload_scripts() {
        // Text and overload arrive in separate chunks or in the same one.
        for body in
            [vec![metadata.clone(), text.clone(), overload.clone()], vec![format!("{metadata}{text}{overload}")]]
        {
            let (attempts, transport) = scripted_bodies(vec![body]);
            let (events, notices) = collect_with_retries(transport, decoder.clone(), 4).await;
            assert_eq!(text_of(&events), "hello");
            assert!(
                matches!(events.last(), Some(Err(ProviderError::Transport { message, retryable: true })) if message.contains("busy")),
                "the turn retries after it dropped the partial output: {events:?}"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert!(notices.is_empty());
        }
    }
}

#[tokio::test]
async fn a_success_status_without_any_sse_event_is_retried_and_then_reported() {
    let decoders = overload_scripts()
        .into_iter()
        .map(|script| script.0)
        .chain([NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() }]);
    for decoder in decoders {
        for body in ["", "<html>login to the hotel network</html>", "{\"error\":\"bad gateway\"}\n"] {
            let (attempts, transport) = scripted_bodies(vec![vec![body.to_owned(), String::new()]]);
            let (events, notices) = collect_with_retries(transport, decoder.clone(), 2).await;
            let [Err(ProviderError::Transport { message, retryable: true })] = events.as_slice() else {
                panic!("{events:?}")
            };
            assert!(message.contains(body.trim()), "{message}");
            assert_eq!(attempts.load(Ordering::SeqCst), 3);
            assert_eq!(notices.len(), 2);
        }
    }
}

#[tokio::test]
async fn repeated_in_stream_overload_stops_at_the_retry_limit() {
    for (decoder, metadata, _, overload, _) in overload_scripts() {
        let (attempts, transport) = scripted_bodies(vec![vec![metadata, overload]]);
        let (events, notices) = collect_with_retries(transport, decoder, 2).await;
        assert!(
            matches!(events.last(), Some(Err(ProviderError::Transport { message, retryable: true })) if message.contains("busy") && message.ends_with("(gave up after 2 retries)")),
            "{events:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(notices.iter().map(|n| n.attempt).collect::<Vec<_>>(), [1, 2]);
    }
}

#[tokio::test(start_paused = true)]
async fn an_idle_stall_is_reported_and_not_replayed() {
    let attempts = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&attempts);
    let transport = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            seen.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                let (silent, rx) = mpsc::channel(1);
                tokio::spawn(async move { silent.closed().await });
                Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
            })
        }),
    });
    let decoder = NativeDecoderSpec::Anthropic { quota_bucket_id: "test".into() };
    let (events, notices) = collect_with_retries(transport, decoder, 4).await;
    assert!(
        matches!(&events[..], [Err(ProviderError::Transport { message, retryable: true })] if message.contains("idle timeout")),
        "{events:?}"
    );
    assert_eq!((attempts.load(Ordering::SeqCst), notices.len()), (1, 0));
}

#[tokio::test]
async fn cancellation_wakes_during_retry_backoff_immediately() {
    let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            Box::pin(async move {
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status: 502,
                    retry_after_ms: None,
                    body: r#"{"error":{"code":502,"message":"EOF","status":"UNAVAILABLE"}}"#.into(),
                }))
            })
        }),
    });

    let hub = Arc::new(HttpStreamHub::with_transport(transport));
    let cancel = CancellationToken::new();
    let mut stream = open_keeper_model_stream(
        NativeStreamContext {
            session_id: "ses_cancel".into(),
            run_id: "run_cancel".into(),
            client: hub,
            tracker: Arc::new(NativeStreamTracker::new()),
            agy_gen_id: None,
        },
        NativeRequest {
            timeouts: idle_after(30),
            retry_policy: RetryPolicy {
                max_retries: 3,
                initial_backoff_ms: 30_000,
                max_backoff_ms: 30_000,
                ..RetryPolicy::default()
            },
            ..NativeRequest::new(
                HttpRequestSpec {
                    url: "http://127.0.0.1:8790/stream".into(),
                    headers: vec![],
                    body: RequestBody::new(&json!({})),
                },
                NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
            )
        },
        cancel.clone(),
    )
    .await
    .unwrap();

    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_bg.cancel();
    });

    let res = tokio::time::timeout(Duration::from_secs(10), next_ev(&mut stream))
        .await
        .expect("cancellation must wake the 30 s backoff promptly");
    assert!(matches!(res, Some(Err(ProviderError::Cancelled))), "{res:?}");
}

#[tokio::test]
async fn responses_keeper_retries_only_the_empty_opening_once() {
    let decoder =
        NativeDecoderSpec::Responses { quota_bucket_id: "relay:test".into(), read_openai_cache_writes: false };
    let created = sse(json!({"type":"response.created","response":{
        "id":"fixture","status":"in_progress","output":[],"usage":null
    }}));
    let done = sse(json!({"type":"response.completed","response":{"status":"completed","id":"fixture","output":[]}}));
    let text = sse(json!({"type":"response.output_text.delta","delta":"reply"}));
    let call = sse(
        json!({"type":"response.output_item.added","item":{"type":"function_call","call_id":"c","name":"run_code"}}),
    );
    let rejection = sse(
        json!({"type":"response.failed","response":{"error":{"code":"invalid_request_error","message":"Request blocked."}}}),
    );
    for (bodies, budget, count, success) in [
        (vec![vec![created.clone()], vec![done.clone()]], 4, 2, true),
        (vec![vec![created.clone()]], 4, 2, false),
        (vec![vec![created.clone(), text.clone()]], 4, 1, false),
        (vec![vec![created.clone(), call]], 4, 1, false),
        (vec![vec![created.clone(), rejection]], 4, 1, false),
        (vec![vec![created.clone()]], 0, 1, false),
    ] {
        let (attempts, transport) = scripted_bodies(bodies);
        let (events, notices) = collect_with_retries(transport, decoder.clone(), budget).await;
        assert_eq!(attempts.load(Ordering::SeqCst), count);
        assert_eq!(notices.len(), count as usize - 1);
        if let Some(notice) = notices.first() {
            assert_eq!(notice.max_retries, 1);
        }
        assert_eq!(events.iter().any(|e| matches!(e, Ok(ModelEvent::Finished { .. }))), success);
        assert_eq!(events.iter().any(Result::is_err), !success);
        assert!(!events.iter().any(|e| matches!(e, Ok(ModelEvent::ToolCall { .. }))));
    }
}
