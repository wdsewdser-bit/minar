//! How long the keeper holds a stream, and where a request may go.

use super::*;

#[tokio::test(start_paused = true)]
async fn a_finished_stream_is_freed_as_soon_as_it_was_read() {
    let (_, transport) = scripted_bodies(vec![vec!["data: {}\n\n".into()]]);
    let (hub, id) = hub_with_request(transport, vec![]);
    let stream = Arc::downgrade(&hub.streams.lock().unwrap()[&id]);

    let started = tokio::time::Instant::now();
    let mut frames = hub.attach_stream(&id, 0).unwrap();
    while frames.recv().await.is_some() {}
    while stream.strong_count() > 0 {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(started.elapsed() < FINISHED_STREAM_TTL / 2, "{:?}", started.elapsed());
}

/// After a hot switch only the keeper still knows the credentials of the request.
#[tokio::test]
async fn an_answer_that_repeats_the_key_of_its_request_stops_in_the_keeper() {
    let chunks = ["data: {\"text\":\"hello sk-test-", "0123456789\"}\n\n", "data: {\"text\":\"later\"}\n\n"];
    let (_, transport) = scripted_bodies(vec![chunks.map(String::from).to_vec()]);
    let headers = vec![("authorization".to_owned(), "Bearer sk-test-0123456789".to_owned())];
    let (hub, id) = hub_with_request(transport, headers);

    let mut frames = hub.attach_stream(&id, 0).unwrap();
    let mut sent = Vec::new();
    let error = loop {
        match frames.recv().await.expect("the last frame says why the answer ends") {
            KeeperHttpFrame::Head { .. } => {}
            KeeperHttpFrame::Chunk { data_b64, .. } => {
                sent.extend(base64::engine::general_purpose::STANDARD.decode(data_b64).unwrap());
            }
            KeeperHttpFrame::Error { message, retryable: false, .. } => break message,
            frame => panic!("{frame:?}"),
        }
    };
    assert_eq!(String::from_utf8(sent).unwrap(), chunks[0]);
    assert_eq!(error, "Upstream echoed a credential; response suppressed");
    assert!(frames.recv().await.is_none());
}

#[tokio::test]
async fn a_cut_tells_how_much_was_sent_and_the_next_reader_goes_on_there() {
    let (chunks, chunk_rx) = mpsc::channel(4);
    let (hub, id) = hub_with_request(answering_from(chunk_rx), vec![]);
    let mut old = hub.attach_stream(&id, 0).unwrap();
    chunks.send(Ok(Bytes::from_static(b"first"))).await.unwrap();
    assert!(matches!(old.recv().await, Some(KeeperHttpFrame::Head { status: 200, .. })));
    assert!(matches!(old.recv().await, Some(KeeperHttpFrame::Chunk { offset: 0, .. })));

    assert!(hub.fence_stream(&id, 7).unwrap());
    let cut = old.recv().await;
    assert!(matches!(cut, Some(KeeperHttpFrame::Fence { deploy_id: 7, offset: 5, head_received: true })), "{cut:?}");
    // Held back until somebody reads on, and the cut is not told again.
    chunks.send(Ok(Bytes::from_static(b"second"))).await.unwrap();
    let mut new = hub.attach_stream(&id, 5).unwrap();
    assert!(old.recv().await.is_none(), "one reader at a time");
    assert!(matches!(new.recv().await, Some(KeeperHttpFrame::Head { .. })));
    assert!(matches!(new.recv().await, Some(KeeperHttpFrame::Chunk { offset: 5, .. })));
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
