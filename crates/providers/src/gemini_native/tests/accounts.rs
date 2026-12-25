//! Which refusals switch the AGY account, and how often a request is sent again.

use super::*;
use crate::agy_accounts::tests::session_with_accounts;
use crate::fake_transport::{answer, refusal, Answer, FakeTransport};
use crate::keeper_http::{with_native_stream_context, HttpStreamHub, NativeStreamContext, NativeStreamTracker};
use crate::temp_dir::TempDir;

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

const OK: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n";

fn out_of_quota() -> Answer {
    refusal(
        429,
        r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You've reached your quota limit. Resets in 1h30m."}}"#,
    )
}

fn signed_out() -> Answer {
    refusal(401, r#"{"error":{"code":401,"status":"UNAUTHENTICATED","message":"AGY account authentication required"}}"#)
}

fn gateway_busy() -> Answer {
    refusal(
        429,
        r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Gateway is busy","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"BUSY","domain":"harness.agy-gateway"}]}}"#,
    )
}

struct Sent {
    text: Result<String, ProviderError>,
    /// The first letters of the accounts that sent the request, in their order.
    senders: String,
    /// The first letter of the account that is active afterwards.
    active: String,
    /// The accounts afterwards: [a, b, c].
    accounts: Vec<Value>,
}

/// One request while a, b and c are logged in and a is active.
async fn send(through_keeper: bool, max_retries: u32, answers: Vec<Answer>) -> Sent {
    let root = TempDir::new();
    let accounts = Arc::new(session_with_accounts(&root, &["a@team.test", "b@team.test", "c@team.test"]));
    let transport = FakeTransport::new(answers);
    let retry_policy = RetryPolicy { max_retries, ..RetryPolicy::default() };
    let provider = GeminiNativeProvider::with_transport(
        GeminiNativeConfig { retry_policy, ..GeminiNativeConfig::agy_gateway() },
        transport.clone(),
    )
    .with_agy_accounts(Arc::clone(&accounts));
    let hello = sample_message("u1", 1, Role::User, vec![Block::Text { text: "hi".into() }], vec![]);
    let request = sample_prepared("gemini-4-neon", ThinkingLevel::High, vec![hello], json!([]));
    let answer = async {
        let mut stream = provider.start(provider.prepare(request)?, CancellationToken::new()).await?;
        let mut text = String::new();
        while let Some(event) = next_event(&mut stream).await {
            if let ModelEvent::TextDelta { text: delta } = event? {
                text.push_str(&delta);
            }
        }
        Ok(text)
    };
    let text = if through_keeper {
        let context = NativeStreamContext {
            session_id: "sess-1".into(),
            run_id: "run-1".into(),
            client: Arc::new(HttpStreamHub::with_transport(transport.clone())),
            tracker: Arc::new(NativeStreamTracker::new()),
            agy_gen_id: None,
        };
        with_native_stream_context(context, answer).await
    } else {
        answer.await
    };

    let status = accounts.status();
    let mut accounts = status["accounts"].as_array().unwrap().clone();
    accounts.sort_by_key(|account| account["email"].to_string());
    let letter = |property: &str, value: &str| {
        let account = accounts.iter().find(|account| account[property] == value).unwrap();
        account["email"].as_str().unwrap()[..1].to_owned()
    };
    let requests = transport.requests();
    let senders = requests.iter().map(|request| {
        let (_, slot) = request.headers.iter().find(|(name, _)| name == "x-harness-agy-account").unwrap();
        letter("slot", slot)
    });
    let senders = senders.collect();
    Sent { text, senders, active: letter("key", status["active"].as_str().unwrap()), accounts }
}

#[tokio::test(start_paused = true)]
async fn a_refused_account_hands_the_request_to_the_next_one() {
    for through_keeper in [false, true] {
        let sent = send(through_keeper, 5, vec![out_of_quota(), signed_out(), answer([OK])]).await;
        assert_eq!(sent.text.unwrap(), "done");
        assert_eq!((sent.senders.as_str(), sent.active.as_str()), ("abc", "c"));
        assert!(sent.accounts[0]["cooldown_until"].as_i64().is_some());
        assert_eq!(sent.accounts[1]["needs_login"], true);
        assert!(sent.accounts[2]["cooldown_until"].is_null());
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_ends_when_every_account_was_refused() {
    for through_keeper in [false, true] {
        let sent = send(through_keeper, 5, vec![out_of_quota(), out_of_quota(), out_of_quota()]).await;
        let err = sent.text.unwrap_err();
        assert!(matches!(err, ProviderError::RateLimited { retry_after_ms: Some(_), .. }), "{err}");
        assert_eq!(sent.senders, "abc");
    }
}

#[tokio::test(start_paused = true)]
async fn a_busy_gateway_says_nothing_about_the_account() {
    for through_keeper in [false, true] {
        let sent = send(through_keeper, 1, vec![gateway_busy(), answer([OK])]).await;
        assert_eq!(sent.text.unwrap(), "done");
        assert_eq!((sent.senders.as_str(), sent.active.as_str()), ("aa", "a"));

        let sent = send(through_keeper, 0, vec![gateway_busy()]).await;
        let err = sent.text.unwrap_err();
        assert!(matches!(&err, ProviderError::RateLimited { message, .. } if message.contains("[BUSY]")), "{err}");
        assert_eq!((sent.senders.as_str(), sent.active.as_str()), ("a", "a"));
        for account in &sent.accounts {
            assert!(account["cooldown_until"].is_null(), "{account}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn answers_that_break_off_use_up_the_retries() {
    let breaks_off = |_| {
        let reset = ProviderError::Transport { message: "connection reset".into(), retryable: true };
        Ok(HttpSseResponse { status: 200, stream: Box::pin(VecChunkStream(VecDeque::from([Err(reset)]))) })
    };
    for through_keeper in [false, true] {
        let sent = send(through_keeper, 2, (0..9).map(breaks_off).collect()).await;
        let err = sent.text.unwrap_err();
        assert!(matches!(err, ProviderError::Transport { .. }), "{err}");
        assert_eq!(sent.senders, "aaa");
    }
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
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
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
        body: RequestBody::new(&Value::Null),
    };
    let policy = GeminiNativeConfig::agy_gateway().retry_policy;
    let res = crate::stream::with_retry_observer(
        Arc::new(move |n| notices_cb.lock().expect("notices").push(n)),
        post_gemini_sse(
            &transport,
            spec,
            &Mutex::new(RetryBudget::new(policy, MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL)),
            None,
            CancellationToken::new(),
        ),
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
