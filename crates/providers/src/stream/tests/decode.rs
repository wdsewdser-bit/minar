use super::*;

#[tokio::test(start_paused = true)]
async fn a_silent_connection_is_closed_at_the_idle_limit() {
    struct DropTrackStream(Arc<AtomicBool>);
    impl Drop for DropTrackStream {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    impl Stream for DropTrackStream {
        type Item = Result<Bytes, ProviderError>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }
    struct NoopDecoder;
    impl SseEventDecoder for NoopDecoder {
        fn on_sse_event(&mut self, _event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
            Ok(Vec::new())
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let mut stream = sse_bytes_to_model_stream_with_idle_timeout(
        Box::pin(DropTrackStream(Arc::clone(&dropped))),
        NoopDecoder,
        CancellationToken::new(),
        Duration::from_millis(50),
    );
    let item = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await;
    assert!(matches!(item, Some(Err(ProviderError::Transport { retryable: true, .. }))));
    assert!(dropped.load(Ordering::SeqCst), "underlying byte stream must be replaced/dropped on idle timeout");
}

#[test]
fn arguments_are_stuck_when_only_blanks_or_the_same_few_characters_come() {
    let numbers: String = (0..5_000).map(|n| format!("{n}, ")).collect();
    for (more, stuck) in [
        (" ".repeat(1_999), false),
        (" ".repeat(2_000), true),
        ("\n  ".repeat(700), true),
        ("\\n".repeat(7_000), false),
        ("\\n".repeat(8_000), true),
        ("one line of some length\\n".repeat(700), true),
        (numbers, false),
    ] {
        let arguments = format!("{{\"code\":\"let r = await h.read('a');{more}");
        assert_eq!(is_stuck(&arguments), stuck, "{} bytes of {:?}", more.len(), &more[..4]);
    }
    assert!(!is_stuck(""));
}
