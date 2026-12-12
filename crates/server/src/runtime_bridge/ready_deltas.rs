//! Coalesce provider text already in the queue *before* any adapter side
//! effects, sequence allocation, or WAL FULL commit. No timer or background
//! writer. All non-text items are strict boundaries, including native markers.
use super::*;

const MAX_PARTS: usize = 16;
const MAX_BYTES: usize = 16 * 1024;
const MAX_DRAIN: std::time::Duration = std::time::Duration::from_millis(4);

trait Fragment {
    fn fragment(&mut self) -> Option<(bool, &mut String)>;
}
impl Fragment for ModelEvent {
    fn fragment(&mut self) -> Option<(bool, &mut String)> {
        match self {
            ModelEvent::TextDelta { text } => Some((false, text)),
            ModelEvent::ReasoningDelta { text } => Some((true, text)),
            _ => None,
        }
    }
}
impl Fragment for BackendEvent {
    fn fragment(&mut self) -> Option<(bool, &mut String)> {
        match self {
            BackendEvent::Model(event) => event.fragment(),
            _ => None,
        }
    }
}

type Item<E> = std::result::Result<E, ProviderError>;
type Source<E> = Pin<Box<dyn Stream<Item = Item<E>> + Send>>;
struct ReadyDeltas<E> {
    inner: Source<E>,
    held: Option<Item<E>>,
    ended: bool,
    previous_kind: Option<bool>,
}
fn wrap<E: Fragment + Send + Unpin + 'static>(inner: Source<E>) -> Source<E> {
    Box::pin(ReadyDeltas {
        inner,
        held: None,
        ended: false,
        previous_kind: None,
    })
}
pub(super) fn model(inner: ModelStream) -> ModelStream {
    wrap(inner)
}
pub(super) fn backend(inner: BackendStream) -> BackendStream {
    wrap(inner)
}

impl<E: Fragment + Unpin> Stream for ReadyDeltas<E> {
    type Item = Item<E>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.ended {
            return Poll::Ready(None);
        }
        let mut first = match this.held.take() {
            Some(item) => item,
            None => match std::task::ready!(this.inner.as_mut().poll_next(cx)) {
                Some(item) => item,
                None => {
                    this.ended = true;
                    return Poll::Ready(None);
                }
            },
        };
        let Some((kind, text)) = first.as_mut().ok().and_then(Fragment::fragment) else {
            this.previous_kind = None;
            return Poll::Ready(Some(first));
        };
        // Always forward the first fragment immediately (including after a
        // tool/usage/step boundary or a switch from reasoning to text).
        if this.previous_kind.replace(kind) != Some(kind) {
            return Poll::Ready(Some(first));
        }
        let started = std::time::Instant::now();
        for _ in 1..MAX_PARTS {
            if text.len() >= MAX_BYTES || started.elapsed() >= MAX_DRAIN {
                break;
            }
            let mut next = match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(next)) => next,
                Poll::Pending => break, // never wait to fill a batch
                Poll::Ready(None) => {
                    this.ended = true;
                    break;
                }
            };
            if let Some((next_kind, chunk)) = next.as_mut().ok().and_then(Fragment::fragment) {
                if next_kind == kind && chunk.len() <= MAX_BYTES - text.len() {
                    text.push_str(chunk);
                    continue;
                }
            }
            this.held = Some(next);
            break;
        }
        Poll::Ready(Some(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{stream, FutureExt};

    fn text(value: &str) -> Item<ModelEvent> {
        Ok(ModelEvent::TextDelta { text: value.into() })
    }
    fn thought(value: &str) -> Item<ModelEvent> {
        Ok(ModelEvent::ReasoningDelta { text: value.into() })
    }

    #[tokio::test]
    async fn first_fragment_is_immediate_and_draining_does_not_wait_for_more() {
        let source = stream::iter([text("首"), text("字"), text("🦀")]).chain(stream::pending());
        let mut out = model(Box::pin(source));
        assert_eq!(out.next().now_or_never(), Some(Some(text("首"))));
        assert_eq!(out.next().now_or_never(), Some(Some(text("字🦀"))));
        assert!(out.next().now_or_never().is_none());
    }

    #[tokio::test]
    async fn tool_usage_error_and_finish_keep_their_boundaries_and_utf8() {
        let tool = Ok(ModelEvent::ToolCall {
            call_id: "id".into(),
            name: "read".into(),
            input: json!({}),
        });
        let usage = Ok(ModelEvent::PartialUsage {
            usage: Default::default(),
        });
        let failed = Err(ProviderError::Transport {
            message: "fixture".into(),
            retryable: false,
        });
        let end = Ok(ModelEvent::Finished {
            finish_reason: "stop".into(),
            native_finish_reason: None,
        });
        let input = vec![
            text("A"),
            text("é"),
            text("中"),
            thought("一"),
            thought("二"),
            thought("三"),
            tool.clone(),
            text("b"),
            text("c"),
            text("d"),
            usage.clone(),
            text("e"),
            text("f"),
            failed.clone(),
            text("g"),
            text("h"),
            text("i"),
            end.clone(),
        ];
        let output = model(Box::pin(stream::iter(input)))
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            output,
            vec![
                text("A"),
                text("é中"),
                thought("一"),
                thought("二三"),
                tool,
                text("b"),
                text("cd"),
                usage,
                text("e"),
                text("f"),
                failed,
                text("g"),
                text("hi"),
                end
            ]
        );
    }

    #[tokio::test]
    async fn never_cross_native_fences_or_checkpoints() {
        let part = |s: &str| text(s).map(BackendEvent::Model);
        let fence = Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
            item: harness_types::events::NativeItem {
                backend: "claude-bridge".into(),
                kind: "keeper_fence".into(),
                payload: json!({"seq":8}),
            },
        }));
        let checkpoint = Ok(BackendEvent::CheckpointCaptured {
            backend_checkpoint_ref: "point".into(),
        });
        let input = vec![
            part("1"),
            part("2"),
            part("3"),
            fence.clone(),
            part("4"),
            part("5"),
            part("6"),
            checkpoint.clone(),
            part("7"),
        ];
        let output = backend(Box::pin(stream::iter(input)))
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            output,
            vec![
                part("1"),
                part("23"),
                fence,
                part("4"),
                part("56"),
                checkpoint,
                part("7")
            ]
        );
    }

    #[tokio::test]
    async fn bound_ready_work_and_preserve_even_oversized_single_fragments() {
        let large = "字".repeat(MAX_BYTES);
        let mut input = vec![text("a"); 4_000];
        input.extend([text(&large), text("b")]);
        let out = model(Box::pin(stream::iter(input)))
            .collect::<Vec<_>>()
            .await;
        let lengths = out
            .iter()
            .map(|e| match e {
                Ok(ModelEvent::TextDelta { text }) => text.len(),
                _ => panic!("expected text"),
            })
            .collect::<Vec<_>>();
        assert_eq!(lengths[0], 1);
        assert!(lengths[..lengths.len() - 2].iter().all(|v| *v <= MAX_PARTS));
        assert_eq!(&lengths[lengths.len() - 2..], &[large.len(), 1]);
        assert_eq!(lengths.iter().sum::<usize>(), 4_001 + large.len());
        assert!(lengths.len() < 500);
        eprintln!(
            "4,000 queued fragments: {} durable text parts",
            lengths.len() - 2
        );
    }
}
