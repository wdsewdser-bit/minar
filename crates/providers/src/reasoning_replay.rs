//! Sends the encrypted reasoning of the running turn back to a Responses interface, until it turns out to be unreadable.
//!
//! One address can stand for several accounts, and none of them can decrypt what another one issued. The first refusal
//! takes the reasoning out of the request, sends it once more, and is remembered for as long as the provider lives.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use futures_core::Stream;
use harness_types::{ModelEvent, ProviderError};
use serde_json::Value;

use crate::stream::{commits_output, current_retry_observer, with_retry_observer};
use crate::{BoxFuture, ModelStream};

type Opening = BoxFuture<Result<ModelStream, ProviderError>>;

#[derive(Clone, Default)]
pub(crate) struct ReasoningReplay {
    refused: Arc<AtomicBool>,
}

impl ReasoningReplay {
    /// Takes the reasoning out of a request to an endpoint that refused it before.
    pub fn apply(&self, body: &mut Value) {
        if self.refused.load(Ordering::Relaxed) {
            remove_reasoning(body);
        }
    }

    /// Opens a stream for `body`. `send` is called again without the reasoning when the endpoint refuses it before it
    /// says anything else.
    pub async fn open(
        self,
        mut body: Value,
        send: impl Fn(Value) -> Opening + Send + 'static,
    ) -> Result<ModelStream, ProviderError> {
        self.apply(&mut body);
        let mut without = body.clone();
        if !remove_reasoning(&mut without) {
            return send(body).await;
        }
        let observer = current_retry_observer();
        let opening = send(body);
        let send_without = move || -> Opening {
            self.refused.store(true, Ordering::Relaxed);
            let again = send(without);
            match observer {
                Some(observer) => Box::pin(with_retry_observer(observer, again)),
                None => again,
            }
        };
        match opening.await {
            Ok(inner) => {
                Ok(Box::pin(ReplayStream { inner, send_without: Some(Box::new(send_without)), opening: None }))
            }
            Err(error) if refuses_reasoning(&error) => send_without().await,
            Err(error) => Err(error),
        }
    }
}

struct ReplayStream {
    inner: ModelStream,
    /// Gone as soon as a part of the answer was used.
    send_without: Option<Box<dyn FnOnce() -> Opening + Send>>,
    opening: Option<Opening>,
}

impl Stream for ReplayStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(opening) = &mut self.opening {
                let opened = ready!(opening.as_mut().poll(cx));
                self.opening = None;
                match opened {
                    Ok(stream) => self.inner = stream,
                    Err(error) => return Poll::Ready(Some(Err(error))),
                }
            }
            let item = ready!(self.inner.as_mut().poll_next(cx));
            match &item {
                Some(Ok(event)) if commits_output(event) => self.send_without = None,
                Some(Err(error)) if refuses_reasoning(error) => {
                    if let Some(send_without) = self.send_without.take() {
                        self.opening = Some(send_without());
                        continue;
                    }
                }
                _ => {}
            }
            return Poll::Ready(item);
        }
    }
}

/// Whether there was any.
fn remove_reasoning(body: &mut Value) -> bool {
    let Some(input) = body["input"].as_array_mut() else { return false };
    let before = input.len();
    input.retain(|item| item["type"] != "reasoning");
    input.len() != before
}

/// Upstreams name the item (`rs_…`), its encrypted content, or the place in the input where an item of this type is
/// not known.
fn refuses_reasoning(error: &ProviderError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    let says = |part: &str| text.contains(part);
    says("encrypted_content")
        || says("encrypted content")
        || says("item rs_")
        || says("'rs_")
        || says("input[") && says("'reasoning'")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::poll_fn;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    const UNREADABLE: &str =
        "HTTP 400: The encrypted content for item rs_1 could not be verified. Reason: Encrypted content \
                              could not be decrypted or parsed. (invalid_encrypted_content)";

    type Reply = Result<Vec<Result<ModelEvent, ProviderError>>, ProviderError>;

    struct Events(VecDeque<Result<ModelEvent, ProviderError>>);

    impl Stream for Events {
        type Item = Result<ModelEvent, ProviderError>;
        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    fn refusal(message: &str) -> ProviderError {
        ProviderError::Protocol { message: message.into() }
    }

    fn text(delta: &str) -> ModelEvent {
        ModelEvent::TextDelta { text: delta.into() }
    }

    /// The types of the input items of every request, and what the caller got.
    async fn exchange(replay: &ReasoningReplay, input: Value, replies: Vec<Reply>) -> (Vec<Vec<String>>, Reply) {
        let replies = Mutex::new(VecDeque::from(replies));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let send = move |body: Value| -> Opening {
            let types = body["input"].as_array().unwrap().iter().map(|item| item["type"].as_str().unwrap().to_owned());
            seen.lock().unwrap().push(types.collect());
            let reply = replies.lock().unwrap().pop_front().expect("a request too many");
            Box::pin(async move { reply.map(|events| Box::pin(Events(events.into())) as ModelStream) })
        };
        let answer = match replay.clone().open(json!({ "model": "m", "input": input }), send).await {
            Ok(mut stream) => {
                let mut events = Vec::new();
                while let Some(event) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                    events.push(event);
                }
                Ok(events)
            }
            Err(error) => Err(error),
        };
        let requests = requests.lock().unwrap().clone();
        (requests, answer)
    }

    fn with_reasoning() -> Value {
        json!([{"type": "message"}, {"type": "reasoning", "encrypted_content": "enc"}, {"type": "function_call"}])
    }

    #[tokio::test]
    async fn a_refusal_of_the_reasoning_sends_the_request_once_more_without_it_and_is_remembered() {
        // Before the stream opens, or as its first item, with or without metadata in front of it.
        let metadata = ModelEvent::ContextSnapshot { input_tokens: 1 };
        let refusals: [Reply; 3] = [
            Err(refusal(UNREADABLE)),
            Ok(vec![Err(refusal(UNREADABLE))]),
            Ok(vec![Ok(metadata), Err(refusal(UNREADABLE))]),
        ];
        for refused in refusals {
            let shape = format!("{refused:?}");
            let replay = ReasoningReplay::default();
            let (requests, answer) =
                exchange(&replay, with_reasoning(), vec![refused, Ok(vec![Ok(text("answer"))])]).await;
            assert_eq!(
                requests,
                [vec!["message", "reasoning", "function_call"], vec!["message", "function_call"]],
                "{shape}"
            );
            assert_eq!(answer.unwrap().last(), Some(&Ok(text("answer"))), "{shape}");

            let (requests, _) = exchange(&replay, with_reasoning(), vec![Ok(vec![Ok(text("answer"))])]).await;
            assert_eq!(requests, [["message", "function_call"]], "{shape}: the next request does not try again");
        }
    }

    #[tokio::test]
    async fn a_second_refusal_and_every_other_error_reach_the_caller() {
        let replay = ReasoningReplay::default();
        let twice = vec![Ok(vec![Err(refusal(UNREADABLE))]), Ok(vec![Err(refusal(UNREADABLE))])];
        let (requests, answer) = exchange(&replay, with_reasoning(), twice).await;
        assert_eq!((requests.len(), answer), (2, Ok(vec![Err(refusal(UNREADABLE))])));

        // The reasoning stays when something else is wrong, or when a part of the answer was already used.
        for reply in [
            Err(refusal("HTTP 400: Unsupported value: 'max' for 'reasoning.effort'")),
            Ok(vec![Err(refusal("HTTP 400: input[2].content is too long"))]),
            Ok(vec![Ok(text("half")), Err(refusal(UNREADABLE))]),
        ] {
            let replay = ReasoningReplay::default();
            let (requests, answer) = exchange(&replay, with_reasoning(), vec![reply.clone()]).await;
            assert_eq!((requests.len(), answer), (1, reply));
            assert!(!replay.refused.load(Ordering::Relaxed));
        }

        // Nothing to take out, so nothing to send again.
        let replay = ReasoningReplay::default();
        let (requests, answer) = exchange(&replay, json!([{"type": "message"}]), vec![Err(refusal(UNREADABLE))]).await;
        assert_eq!((requests.len(), answer), (1, Err(refusal(UNREADABLE))));
    }

    #[test]
    fn refusals_of_reasoning_items_are_recognised_by_what_they_name() {
        for message in [
            UNREADABLE,
            "Item 'rs_1' of type 'reasoning' was provided without its required following item.",
            "Item with id 'rs_1' not found. Items are not persisted when `store` is set to false.",
            "Unknown parameter: 'input[1].encrypted_content'.",
            "Invalid value: 'reasoning'. Supported values are: 'message' and 'function_call'. (input[1].type)",
        ] {
            assert!(refuses_reasoning(&refusal(message)), "{message}");
        }
    }
}
