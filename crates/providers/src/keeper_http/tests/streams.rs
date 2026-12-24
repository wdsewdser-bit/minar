//! How long the keeper holds a stream, and where a request may go.

use super::*;

#[tokio::test(start_paused = true)]
async fn a_finished_stream_is_freed_as_soon_as_it_was_read() {
    let (_, transport) = scripted_bodies(vec![vec!["data: {}\n\n".into()]]);
    let hub = HttpStreamHub::with_transport(transport);
    let spec =
        HttpRequestSpec { url: "https://upstream.test/v1".into(), headers: vec![], body: RequestBody::new(&json!({})) };
    let request = NativeRequest::new(spec, NativeDecoderSpec::Anthropic { quota_bucket_id: "test".into() });
    let id = hub.open_stream(KeeperHttpOpen::new(&request, None));
    let stream = Arc::downgrade(&hub.streams.lock().unwrap()[&id]);

    let started = tokio::time::Instant::now();
    let mut frames = hub.attach_stream(&id, 0).unwrap();
    while frames.recv().await.is_some() {}
    while stream.strong_count() > 0 {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(started.elapsed() < FINISHED_STREAM_TTL / 2, "{:?}", started.elapsed());
}

#[tokio::test]
async fn a_request_that_must_stay_with_its_host_does_not_follow_a_redirect() {
    for follow_redirects in [true, false] {
        let (elsewhere, moved_requests) = answering_server("400 Bad Request".into()).await;
        let (url, _) = answering_server(format!("307 Temporary Redirect\r\nlocation: {elsewhere}")).await;
        let request = NativeRequest {
            follow_redirects,
            ..NativeRequest::new(
                HttpRequestSpec { url, headers: vec![], body: RequestBody::new(&json!({"input": "private"})) },
                NativeDecoderSpec::Responses { quota_bucket_id: "test".into(), read_openai_cache_writes: false },
            )
        };
        let hub = Arc::new(HttpStreamHub::new(None));
        let mut stream =
            open_keeper_model_stream(stream_context(hub), request, CancellationToken::new()).await.unwrap();

        let error = next_ev(&mut stream).await.unwrap().unwrap_err().to_string();
        let (status, forwarded) = if follow_redirects { ("400", 1) } else { ("307", 0) };
        assert!(error.contains(status), "{error}");
        assert_eq!(moved_requests.load(Ordering::SeqCst), forwarded);
    }
}

/// Opens one stream after another; `gate` holds back the answer to an open.
struct RecordingClient {
    gate: tokio::sync::Semaphore,
    attach_fails: bool,
    cancelled: Mutex<Vec<String>>,
}

impl KeeperHttpClient for Arc<RecordingClient> {
    fn open(&self, _: KeeperHttpOpen) -> BoxFuture<Result<String, ProviderError>> {
        let this = Arc::clone(self);
        Box::pin(async move {
            this.gate.acquire().await.unwrap().forget();
            Ok("opened".to_owned())
        })
    }
    fn reopen(&self, _: String) -> BoxFuture<Result<String, ProviderError>> {
        unreachable!("no retry in these tests")
    }
    fn attach(&self, _: String, _: u64) -> BoxFuture<Result<mpsc::Receiver<KeeperHttpFrame>, ProviderError>> {
        let lost = ProviderError::Transport { message: "keeper connection lost".into(), retryable: true };
        let result = if self.attach_fails { Err(lost) } else { Ok(mpsc::channel(1).1) };
        Box::pin(async move { result })
    }
    fn fence(&self, _: String, _: u64) -> BoxFuture<Result<bool, ProviderError>> {
        Box::pin(async { Ok(false) })
    }
    fn resume(&self, _: String, _: u64) -> BoxFuture<Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
    fn cancel(&self, stream_id: String) -> BoxFuture<Result<(), ProviderError>> {
        self.cancelled.lock().unwrap().push(stream_id);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(start_paused = true)]
async fn a_stream_opened_for_a_caller_that_is_gone_is_cancelled() {
    for attach_fails in [false, true] {
        let client = Arc::new(RecordingClient {
            gate: tokio::sync::Semaphore::new(0),
            attach_fails,
            cancelled: Mutex::default(),
        });
        let opening = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_gone".into(),
                run_id: "run_gone".into(),
                client: Arc::new(Arc::clone(&client)),
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            },
            NativeRequest {
                timeouts: idle_after(30),
                ..NativeRequest::new(
                    HttpRequestSpec {
                        url: "https://upstream.test/v1".into(),
                        headers: vec![],
                        body: RequestBody::new(&json!({})),
                    },
                    NativeDecoderSpec::Anthropic { quota_bucket_id: "test".into() },
                )
            },
            CancellationToken::new(),
        );
        if attach_fails {
            client.gate.add_permits(1);
            assert!(matches!(opening.await, Err(ProviderError::Transport { .. })));
        } else {
            // The caller gives up while the keeper is still answering.
            assert!(tokio::time::timeout(Duration::from_secs(1), opening).await.is_err());
            client.gate.add_permits(1);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*client.cancelled.lock().unwrap(), ["opened"], "attach fails: {attach_fails}");
    }
}
