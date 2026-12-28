//! A part of a request that not every endpoint takes.
//!
//! What an address refuses is not known before it answers: it can stand for several accounts or servers. After a
//! refusal the request goes out once more without the part. When that is answered, later requests to the same model
//! leave the part out from the start, for as long as the provider lives.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};

use futures_core::Stream;
use harness_types::{ModelEvent, ProviderError};
use serde_json::Value;

use crate::stream::{commits_output, current_retry_observer, with_retry_observer};
use crate::{BoxFuture, ModelStream, RequestBody};

type Opening = BoxFuture<Result<ModelStream, ProviderError>>;
pub(crate) type Headers = Vec<(String, String)>;

#[derive(Clone)]
pub(crate) struct OptionalPart {
    remove: fn(&mut Value) -> bool,
    refuses: fn(&ProviderError) -> bool,
    /// The models that answer only without the part.
    refused_by: Arc<Mutex<HashSet<String>>>,
}

impl OptionalPart {
    /// `remove` takes the part out of a request body and tells whether there was any. `refuses` tells whether an
    /// error can be about it.
    pub fn new(remove: fn(&mut Value) -> bool, refuses: fn(&ProviderError) -> bool) -> Self {
        Self { remove, refuses, refused_by: Arc::default() }
    }

    /// Whether the model of a request refused the part before.
    pub fn is_refused(&self, body: &Value) -> bool {
        self.refused_by.lock().expect("refused parts lock").contains(model_of(body))
    }

    /// Takes the part out of a request to a model that refused it before.
    pub fn leave_out_if_refused(&self, body: &mut Value) {
        if self.is_refused(body) {
            (self.remove)(body);
        }
    }

    /// For a part that cannot be taken out of a finished body: `without` is the request written without it.
    pub fn write_both(&self, body: &Value, without: Option<Value>) -> (RequestBody, Option<WithoutPart>) {
        let without = without.map(|body| WithoutPart { part: self.clone(), body, headers: None });
        (RequestBody::new(body), without)
    }

    /// Writes a request body, and keeps what it takes to send the request again without the part.
    pub fn write(&self, mut body: Value) -> (RequestBody, Option<WithoutPart>) {
        self.leave_out_if_refused(&mut body);
        let whole = RequestBody::new(&body);
        let without = (self.remove)(&mut body).then(|| WithoutPart { part: self.clone(), body, headers: None });
        (whole, without)
    }
}

/// A request body whose optional part is gone.
#[derive(Clone)]
pub(crate) struct WithoutPart {
    part: OptionalPart,
    body: Value,
    headers: Option<Headers>,
}

impl WithoutPart {
    /// For a part that some of the headers belong to: `headers` writes those of the body without it.
    pub fn with_headers(mut self, headers: impl FnOnce(&Value) -> Headers) -> Self {
        self.headers = Some(headers(&self.body));
        self
    }

    /// Opens a stream for `whole`. `send` is called again without the part when the endpoint refuses the request before
    /// it says anything else, and gets the headers of that request if they are not the same.
    pub async fn open_after(
        self,
        whole: RequestBody,
        send: impl Fn(RequestBody, Option<Headers>) -> Opening + Send + 'static,
    ) -> Result<ModelStream, ProviderError> {
        let Self { part, body, headers } = self;
        let model = model_of(&body).to_owned();
        let observer = current_retry_observer();
        let opening = send(whole, None);
        let send_without = move || -> Opening {
            let again = send(RequestBody::new(&body), headers);
            match observer {
                Some(observer) => Box::pin(with_retry_observer(observer, again)),
                None => again,
            }
        };
        let (inner, attempt) = match opening.await {
            Ok(inner) => (inner, Attempt::With(Box::new(send_without))),
            Err(error) if (part.refuses)(&error) => (send_without().await?, Attempt::Without),
            Err(error) => return Err(error),
        };
        Ok(Box::pin(OptionalPartStream { part, model, inner, attempt, opening: None }))
    }
}

fn model_of(body: &Value) -> &str {
    body["model"].as_str().unwrap_or_default()
}

/// Which request the stream belongs to, until a part of its answer was used.
enum Attempt {
    With(Box<dyn FnOnce() -> Opening + Send>),
    Without,
    Answered,
}

struct OptionalPartStream {
    part: OptionalPart,
    model: String,
    inner: ModelStream,
    attempt: Attempt,
    /// The request without the part, on its way.
    opening: Option<Opening>,
}

impl Stream for OptionalPartStream {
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
                Some(Ok(event)) if commits_output(event) => {
                    if let Attempt::Without = std::mem::replace(&mut self.attempt, Attempt::Answered) {
                        self.part.refused_by.lock().expect("refused parts lock").insert(self.model.clone());
                    }
                }
                Some(Err(error)) if matches!(self.attempt, Attempt::With(_)) && (self.part.refuses)(error) => {
                    if let Attempt::With(send_without) = std::mem::replace(&mut self.attempt, Attempt::Without) {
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::poll_fn;

    use serde_json::json;

    use super::*;

    const REFUSED: &str = "HTTP 400 client error: unknown field extra";

    type Reply = Result<Vec<Result<ModelEvent, ProviderError>>, ProviderError>;

    struct Events(VecDeque<Result<ModelEvent, ProviderError>>);

    impl Stream for Events {
        type Item = Result<ModelEvent, ProviderError>;
        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    fn extra() -> OptionalPart {
        OptionalPart::new(
            |body| body.as_object_mut().unwrap().remove("extra").is_some(),
            |error| error.to_string().contains("extra"),
        )
    }

    fn refusal(message: &str) -> ProviderError {
        ProviderError::Protocol { message: message.into() }
    }

    fn text(delta: &str) -> ModelEvent {
        ModelEvent::TextDelta { text: delta.into() }
    }

    fn answer() -> Reply {
        Ok(vec![Ok(text("answer"))])
    }

    /// Whether each request had the part, and what the caller got.
    async fn exchange(part: &OptionalPart, body: Value, replies: Vec<Reply>) -> (Vec<bool>, Reply) {
        let replies = Mutex::new(VecDeque::from(replies));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let send = move |body: RequestBody, _| -> Opening {
            let body = body.json();
            assert_eq!(body["kept"], true, "only the part goes");
            seen.lock().unwrap().push(body.get("extra").is_some());
            let reply = replies.lock().unwrap().pop_front().expect("a request too many");
            Box::pin(async move { reply.map(|events| Box::pin(Events(events.into())) as ModelStream) })
        };
        let (whole, without) = part.write(body);
        let opened = match without {
            Some(without) => without.open_after(whole, send).await,
            None => send(whole, None).await,
        };
        let answer = match opened {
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

    fn with_extra(model: &str) -> Value {
        json!({ "model": model, "kept": true, "extra": 1 })
    }

    #[tokio::test]
    async fn a_refusal_of_the_part_sends_the_request_once_more_without_it_and_is_remembered_for_the_model() {
        // Before the stream opens, or as its first item, with or without metadata in front of it.
        let metadata =
            [ModelEvent::ContextSnapshot { input_tokens: 1 }, ModelEvent::ThinkingProgress { estimated_tokens: 50 }];
        let refusals: [Reply; 3] = [
            Err(refusal(REFUSED)),
            Ok(vec![Err(refusal(REFUSED))]),
            Ok(metadata.map(Ok).into_iter().chain([Err(refusal(REFUSED))]).collect()),
        ];
        for refused in refusals {
            let shape = format!("{refused:?}");
            let part = extra();
            let (requests, reply) = exchange(&part, with_extra("m"), vec![refused, answer()]).await;
            assert_eq!(requests, [true, false], "{shape}");
            assert_eq!(reply.unwrap().last(), Some(&Ok(text("answer"))), "{shape}");

            let (requests, _) = exchange(&part, with_extra("m"), vec![answer()]).await;
            assert_eq!(requests, [false], "{shape}: the next request does not try again");
            let (requests, _) = exchange(&part, with_extra("other"), vec![answer()]).await;
            assert_eq!(requests, [true], "{shape}: another model may take it");
        }
    }

    #[tokio::test]
    async fn a_second_refusal_reaches_the_caller_and_proves_nothing_about_the_part() {
        let twice: [Vec<Reply>; 2] = [
            vec![Ok(vec![Err(refusal(REFUSED))]), Ok(vec![Err(refusal(REFUSED))])],
            vec![Err(refusal(REFUSED)), Ok(vec![Err(refusal(REFUSED))])],
        ];
        for replies in twice {
            let part = extra();
            let (requests, reply) = exchange(&part, with_extra("m"), replies).await;
            assert_eq!((requests, reply), (vec![true, false], Ok(vec![Err(refusal(REFUSED))])));
            let (requests, _) = exchange(&part, with_extra("m"), vec![answer()]).await;
            assert_eq!(requests, [true], "something else was wrong with that request");
        }
    }

    #[tokio::test]
    async fn every_other_error_reaches_the_caller_at_once() {
        // The part stays when something else is wrong, or when a part of the answer was already used.
        for reply in [
            Err(refusal("HTTP 400 client error: unknown model")),
            Ok(vec![Err(refusal("HTTP 400 client error: unknown model"))]),
            Ok(vec![Ok(text("half")), Err(refusal(REFUSED))]),
        ] {
            let part = extra();
            let (requests, got) = exchange(&part, with_extra("m"), vec![reply.clone()]).await;
            assert_eq!((requests, got), (vec![true], reply));
            let (requests, _) = exchange(&part, with_extra("m"), vec![answer()]).await;
            assert_eq!(requests, [true], "not remembered");
        }

        // Nothing to take out, so nothing to send again.
        let body = json!({ "model": "m", "kept": true });
        let (requests, got) = exchange(&extra(), body, vec![Err(refusal(REFUSED))]).await;
        assert_eq!((requests, got), (vec![false], Err(refusal(REFUSED))));
    }
}
