use super::*;

/// A 503 and an answer that breaks off take turns.
struct RefusesThenBreaksOff(Arc<AtomicUsize>);

impl HttpTransport for RefusesThenBreaksOff {
    fn post_sse(
        &self,
        _req: HttpRequestSpec,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        let refused = self.0.fetch_add(1, Ordering::SeqCst).is_multiple_of(2);
        Box::pin(async move {
            if refused {
                let busy = HttpStatusFailure { status: 503, body: "busy".into(), retry_after_ms: None };
                return Err(HttpTransportError::Status(busy));
            }
            let stream = VecStream(VecDeque::from([Err(transport_error("connection reset"))]));
            Ok(HttpSseResponse { status: 200, stream: Box::pin(stream) })
        })
    }
}

struct NoDecoder;

impl SseEventDecoder for NoDecoder {
    fn on_sse_event(&mut self, _event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        Ok(Vec::new())
    }
}

#[tokio::test(start_paused = true)]
async fn refusals_and_broken_answers_share_the_retries_and_the_last_error_says_so() {
    for (max_retries, last_error) in [
        (0, "HTTP 503 upstream error: busy"),
        (1, "connection reset (gave up after 1 retry)"),
        (2, "HTTP 503 upstream error: busy (gave up after 2 retries)"),
        (5, "connection reset (gave up after 5 retries)"),
    ] {
        let requests = Arc::new(AtomicUsize::new(0));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&notices);
        let observer: RetryObserver = Arc::new(move |notice| observed.lock().unwrap().push(notice.attempt));
        let spec = HttpRequestSpec {
            url: "http://127.0.0.1/sse".into(),
            headers: vec![],
            body: RequestBody::new(&Value::Null),
        };
        let opened = with_retry_observer(
            observer,
            open_model_stream(
                Arc::new(RefusesThenBreaksOff(Arc::clone(&requests))),
                spec,
                RetryPolicy { max_retries, ..RetryPolicy::default() },
                CancellationToken::new(),
                Duration::from_secs(5),
                || NoDecoder,
            ),
        )
        .await;
        let err = match opened {
            Ok(mut stream) => std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.unwrap().unwrap_err(),
            Err(err) => err,
        };
        assert_eq!(err, transport_error(last_error));
        assert_eq!(requests.load(Ordering::SeqCst), max_retries as usize + 1);
        assert_eq!(*notices.lock().unwrap(), (1..=max_retries).collect::<Vec<_>>());
    }
}

#[tokio::test(start_paused = true)]
async fn opening_stream_retries_pre_output_transport_decode_error_unless_max_retries_zero() {
    struct DecodeErrorThenOkTransport {
        hits: Arc<AtomicUsize>,
    }
    impl HttpTransport for DecodeErrorThenOkTransport {
        fn post_sse(
            &self,
            _req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            let n = self.hits.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    let stream = VecStream(VecDeque::from([Err(ProviderError::Transport {
                        message: "error decoding response body".into(),
                        retryable: true,
                    })]));
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(stream) })
                } else {
                    let stream = VecStream(VecDeque::from([Ok(Bytes::from_static(b"data: ok\n\n"))]));
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(stream) })
                }
            })
        }
    }
    struct OkDecoder;
    impl SseEventDecoder for OkDecoder {
        fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
            Ok(vec![
                ModelEvent::TextDelta { text: event.data },
                ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
            ])
        }
    }

    // Standard API / ChatGPT policy retries pre-output body decode errors transparently.
    let hits = Arc::new(AtomicUsize::new(0));
    let transport: Arc<dyn HttpTransport> = Arc::new(DecodeErrorThenOkTransport { hits: Arc::clone(&hits) });
    let spec =
        HttpRequestSpec { url: "http://127.0.0.1/sse".into(), headers: vec![], body: RequestBody::new(&Value::Null) };
    let mut stream = open_model_stream(
        Arc::clone(&transport),
        spec.clone(),
        RetryPolicy { max_retries: 2, initial_backoff_ms: 10, max_backoff_ms: 50, multiplier: 2.0 },
        CancellationToken::new(),
        Duration::from_secs(5),
        || OkDecoder,
    )
    .await
    .unwrap();
    let first = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.unwrap().unwrap();
    assert!(matches!(first, ModelEvent::TextDelta { text } if text == "ok"));
    assert_eq!(hits.load(Ordering::SeqCst), 2, "must reopen once after pre-output decode error");

    // Persistent (max_retries == 0) must never replay on transport error.
    let hits_zero = Arc::new(AtomicUsize::new(0));
    let transport_zero: Arc<dyn HttpTransport> = Arc::new(DecodeErrorThenOkTransport { hits: Arc::clone(&hits_zero) });
    let mut stream_zero = open_model_stream(
        transport_zero,
        spec,
        RetryPolicy { max_retries: 0, initial_backoff_ms: 10, max_backoff_ms: 50, multiplier: 2.0 },
        CancellationToken::new(),
        Duration::from_secs(5),
        || OkDecoder,
    )
    .await
    .unwrap();
    let err = std::future::poll_fn(|cx| stream_zero.as_mut().poll_next(cx)).await.unwrap();
    assert!(matches!(err, Err(ProviderError::Transport { retryable: true, .. })));
    assert_eq!(hits_zero.load(Ordering::SeqCst), 1);
}
