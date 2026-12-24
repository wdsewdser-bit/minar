//! Which refusals switch the AGY account, and how often a request is sent again.

use super::*;

#[test]
fn http_error_mapping_preserves_status_and_google_reason_codes() {
    let make_err = |status: u16, gstatus: &str, reason: &str, message: &str| HttpStatusFailure {
        status,
        retry_after_ms: None,
        body: json!({
            "error": {
                "code": status,
                "message": message,
                "status": gstatus,
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": reason,
                    "domain": "harness.agy-gateway"
                }]
            }
        })
        .to_string(),
    };

    let (e_contents, retry1, _) = classify_gemini_http_failure(make_err(
        400,
        "INVALID_ARGUMENT",
        "INVALID_CONTENTS",
        "contents must be an array",
    ));
    assert!(!retry1);
    assert!(matches!(e_contents, ProviderError::Protocol { .. }));
    assert!(e_contents.to_string().contains("HTTP 400"));
    assert!(e_contents.to_string().contains("INVALID_CONTENTS"));

    let (e_model, retry2, _) = classify_gemini_http_failure(make_err(
        400,
        "INVALID_ARGUMENT",
        "UNSUPPORTED_MODEL",
        "Use a Gemini 4 model from agy models",
    ));
    assert!(!retry2);
    assert!(e_model.to_string().contains("UNSUPPORTED_MODEL"));

    let (e_busy, retry3, _) =
        classify_gemini_http_failure(make_err(429, "RESOURCE_EXHAUSTED", "BUSY", "Gateway is busy"));
    assert!(retry3);
    assert!(matches!(e_busy, ProviderError::RateLimited { .. }));
    assert!(e_busy.to_string().contains("HTTP 429"));
    assert!(e_busy.to_string().contains("BUSY"));

    let (e_noreq, _, _) = classify_gemini_http_failure(make_err(
        502,
        "UNAVAILABLE",
        "AGY_NO_REQUEST",
        "agy exited before sending a generation request",
    ));
    assert!(matches!(e_noreq, ProviderError::Transport { .. }));
    assert!(e_noreq.to_string().contains("HTTP 502"));
    assert!(e_noreq.to_string().contains("AGY_NO_REQUEST"));
}

/// A pool of signed-in AGY accounts in a directory of its own. The first one is active.
fn account_pool(emails: &[&str]) -> (crate::temp_dir::TempDir, Arc<crate::agy_accounts::AgyAccountSession>) {
    let root = crate::temp_dir::TempDir::new();
    let accounts = crate::agy_accounts::AgyAccountSession::with_root(root.to_path_buf(), None);
    for (i, email) in emails.iter().enumerate() {
        let staging = root.join(format!("_staging-seed-{i}"));
        let cli = staging.join("antigravity-cli");
        std::fs::create_dir_all(&cli).unwrap();
        std::fs::write(staging.join("antigravity-unified-session"), "").unwrap();
        let token = json!({
            "token": { "access_token": format!("tok-{i}"), "refresh_token": format!("rt-{i}") },
            "id_token_email": email
        });
        std::fs::write(cli.join("antigravity-oauth-token-unified"), token.to_string()).unwrap();
        accounts.commit_staging_dir(None, &staging, Some((*email).to_owned()), 10_000).unwrap();
    }
    accounts.switch_account(&crate::agy_accounts::account_key_for_email(emails[0])).unwrap();
    (root, Arc::new(accounts))
}

#[tokio::test]
async fn agy_multi_account_rotates_on_429_and_401_and_passes_slot_header() {
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    struct BytesOnce(Option<Bytes>);
    impl futures_core::Stream for BytesOnce {
        type Item = Result<Bytes, ProviderError>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.take().map(Ok))
        }
    }

    struct ScriptedTransport {
        seen_slots: Arc<Mutex<Vec<Option<String>>>>,
        responses: Mutex<VecDeque<Result<crate::stream::HttpSseResponse, HttpTransportError>>>,
    }

    impl HttpTransport for ScriptedTransport {
        fn post_sse(
            &self,
            request: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
            let slot = request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-harness-agy-account"))
                .map(|(_, v)| v.clone());
            self.seen_slots.lock().unwrap().push(slot);
            let next = self.responses.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { next })
        }
    }

    let (_root, accounts) = account_pool(&["a@team.test", "b@team.test", "c@team.test"]);
    let key_a = crate::agy_accounts::account_key_for_email("a@team.test");
    let key_b = crate::agy_accounts::account_key_for_email("b@team.test");
    let key_c = crate::agy_accounts::account_key_for_email("c@team.test");

    let status_before = accounts.status();
    let slot_of = |key: &str| -> String {
        status_before["accounts"].as_array().unwrap().iter().find(|a| a["key"] == key).unwrap()["slot"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let slot_a = slot_of(&key_a);
    let slot_b = slot_of(&key_b);
    let slot_c = slot_of(&key_c);

    let sse_ok: &'static [u8] = br#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok-from-c"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4}}

"#;
    let ok_stream: crate::ByteChunkStream = Box::pin(BytesOnce(Some(Bytes::from_static(sse_ok))));
    let seen_slots = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(ScriptedTransport {
            seen_slots: Arc::clone(&seen_slots),
            responses: Mutex::new(VecDeque::from([
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status: 429,
                    body: r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You've reached your quota limit. Resets in 1h30m."}}"#.to_owned(),
                    retry_after_ms: None,
                })),
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status: 401,
                    body: r#"{"error":{"code":401,"status":"UNAUTHENTICATED","message":"AGY account authentication required"}}"#.to_owned(),
                    retry_after_ms: None,
                })),
                Ok(crate::stream::HttpSseResponse {
                    status: 200,
                    stream: ok_stream,
                }),
            ])),
        });

    let provider = GeminiNativeProvider::with_transport(GeminiNativeConfig::agy_gateway(), transport)
        .with_agy_accounts(Arc::clone(&accounts));

    let req = sample_prepared(
        "gemini-4-neon",
        ThinkingLevel::High,
        vec![sample_message("u1", 1, Role::User, vec![Block::Text { text: "hi".into() }], vec![])],
        json!([]),
    );
    let wire = provider.prepare(req).unwrap();
    let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let mut text = String::new();
    while let Some(ev) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        if let Ok(ModelEvent::TextDelta { text: delta }) = ev {
            text.push_str(&delta);
        }
    }
    assert_eq!(text, "ok-from-c");
    assert_eq!(*seen_slots.lock().unwrap(), vec![Some(slot_a), Some(slot_b), Some(slot_c)]);
    let status_after = accounts.status();
    assert_eq!(status_after["active"], key_c);
    let accs = status_after["accounts"].as_array().unwrap();
    assert!(accs.iter().find(|a| a["key"] == key_a).unwrap()["cooldown_until"].as_i64().is_some());
    assert_eq!(accs.iter().find(|a| a["key"] == key_b).unwrap()["needs_login"], true);
}

#[tokio::test]
async fn agy_gateway_busy_does_not_cool_down_or_rotate_accounts() {
    use std::sync::Mutex;

    struct AlwaysBusyTransport {
        seen_slots: Arc<Mutex<Vec<Option<String>>>>,
    }
    impl HttpTransport for AlwaysBusyTransport {
        fn post_sse(
            &self,
            req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
            let slot = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-harness-agy-account"))
                .map(|(_, v)| v.clone());
            self.seen_slots.lock().unwrap().push(slot);
            Box::pin(async {
                Err(HttpTransportError::Status(HttpStatusFailure {
                        status: 429,
                        body: r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Gateway is busy","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"BUSY","domain":"harness.agy-gateway"}]}}"#.to_owned(),
                        retry_after_ms: None,
                    }))
            })
        }
    }

    let (_root, accounts) = account_pool(&["a@team.test", "b@team.test"]);
    let key_a = crate::agy_accounts::account_key_for_email("a@team.test");

    let seen_slots = Arc::new(Mutex::new(Vec::new()));
    let transport: Arc<dyn HttpTransport> = Arc::new(AlwaysBusyTransport { seen_slots: Arc::clone(&seen_slots) });
    let spec = HttpRequestSpec {
        url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent".to_owned(),
        headers: Vec::new(),
        body: json!({}),
    };
    let policy = RetryPolicy { max_retries: 0, ..RetryPolicy::default() };

    let Err(err) = post_gemini_sse(
        &transport,
        spec,
        &Mutex::new(gemini_retry_budget(policy)),
        Some(&accounts),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected BUSY RateLimited error");
    };
    assert!(matches!(err, ProviderError::RateLimited { ref message, .. } if message.contains("[BUSY]")));
    assert_eq!(seen_slots.lock().unwrap().len(), 1);

    let status_after = accounts.status();
    assert_eq!(status_after["active"], key_a);
    for acc in status_after["accounts"].as_array().unwrap() {
        assert!(acc["cooldown_until"].is_null(), "BUSY must not cool down account: {acc}");
    }
}

/// A pool of accounts must not hand out fresh retries each time an answer breaks off before its first event.
#[tokio::test(start_paused = true)]
async fn answers_that_break_off_use_up_the_retries_with_an_account_pool_too() {
    struct BreaksOff(Arc<AtomicUsize>);
    impl HttpTransport for BreaksOff {
        fn post_sse(
            &self,
            _req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let reset = ProviderError::Transport { message: "connection reset".into(), retryable: true };
            let stream = Box::pin(VecChunkStream(VecDeque::from([Err(reset)])));
            Box::pin(async move { Ok(crate::stream::HttpSseResponse { status: 200, stream }) })
        }
    }

    let (_root, accounts) = account_pool(&["a@team.test"]);
    let requests = Arc::new(AtomicUsize::new(0));
    let mut config = GeminiNativeConfig::agy_gateway();
    config.retry_policy.max_retries = 2;
    let provider = GeminiNativeProvider::with_transport(config, Arc::new(BreaksOff(Arc::clone(&requests))))
        .with_agy_accounts(accounts);
    let message = sample_message("u1", 1, Role::User, vec![Block::Text { text: "hi".into() }], vec![]);
    let request = sample_prepared("gemini-4-neon", ThinkingLevel::High, vec![message], json!([]));
    let wire = provider.prepare(request).unwrap();
    let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let answer = poll_fn(|cx| stream.as_mut().poll_next(cx));
    let first = tokio::time::timeout(Duration::from_secs(600), answer).await.expect("the retries never end");
    assert!(matches!(first, Some(Err(ProviderError::Transport { .. }))), "{first:?}");
    assert_eq!(requests.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn slow_upstream_header_timeout_caps_at_one_retry_and_notifies_observer() {
    use std::sync::atomic::AtomicUsize;

    struct SlowTimeout502Transport(Arc<AtomicUsize>);
    impl HttpTransport for SlowTimeout502Transport {
        fn post_sse(
            &self,
            _req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
            let hits = Arc::clone(&self.0);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(300)).await;
                Err(HttpTransportError::Status(HttpStatusFailure {
                        status: 502,
                        retry_after_ms: None,
                        body: r#"{"error":{"code":502,"message":"Gemini rejected the upstream request (upstream HTTP 502: upstream: Post \"https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse\": net/http: timeout awaiting response headers)","status":"UNAVAILABLE","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"UPSTREAM_REJECTED"}]}}"#.into(),
                    }))
            })
        }
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let notices = Arc::new(Mutex::new(Vec::<crate::stream::RetryNotice>::new()));
    let notices_cb = Arc::clone(&notices);
    let transport: Arc<dyn HttpTransport> = Arc::new(SlowTimeout502Transport(Arc::clone(&hits)));
    let spec = HttpRequestSpec {
        url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse".into(),
        headers: vec![],
        body: Value::Null,
    };
    let policy = GeminiNativeConfig::agy_gateway().retry_policy;
    let res = crate::stream::with_retry_observer(
        Arc::new(move |n| notices_cb.lock().expect("notices").push(n)),
        post_gemini_sse(&transport, spec, &Mutex::new(gemini_retry_budget(policy)), None, CancellationToken::new()),
    )
    .await;
    assert!(res.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 2, "300s header timeout should retry at most once (2 total attempts)");
    let recorded = notices.lock().expect("notices").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].attempt, 1);
    assert_eq!(recorded[0].max_retries, 5);
    assert_eq!(recorded[0].reason, "上游响应超时");
}

#[test]
fn is_upstream_header_timeout_recognizes_agy_timeout_and_idle_ladder() {
    assert_eq!(DEFAULT_AGY_GATEWAY_IDLE_TIMEOUT, Duration::from_secs(330));
    let err = ProviderError::Transport {
        message: "Gemini gateway HTTP 504 [AGY_TIMEOUT]: Timed out waiting for Gemini".into(),
        retryable: true,
    };
    assert!(crate::stream::is_header_timeout(&err));
}
