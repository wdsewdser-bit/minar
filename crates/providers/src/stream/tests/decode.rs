use super::*;

#[tokio::test(start_paused = true)]
async fn idle_timeout_drops_underlying_chunk_stream_immediately() {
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
