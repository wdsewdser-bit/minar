//! A model API without a network.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_core::Stream;
use harness_providers::{
    BoxFuture, ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport, HttpTransportError,
};
use harness_types::ProviderError;
use tokio_util::sync::CancellationToken;

pub type Answer = Result<HttpSseResponse, HttpTransportError>;

/// Gives the prepared answers in their order and keeps the requests.
pub struct FakeTransport {
    answers: Mutex<VecDeque<Answer>>,
    requests: Mutex<Vec<HttpRequestSpec>>,
}

impl FakeTransport {
    pub fn new(answers: impl IntoIterator<Item = Answer>) -> Arc<Self> {
        Arc::new(Self { answers: Mutex::new(answers.into_iter().collect()), requests: Mutex::default() })
    }

    pub fn requests(&self) -> Vec<HttpRequestSpec> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for FakeTransport {
    fn post_sse(&self, request: HttpRequestSpec, _: CancellationToken) -> BoxFuture<Answer> {
        self.requests.lock().unwrap().push(request);
        let answer = self.answers.lock().unwrap().pop_front().expect("one request more than prepared answers");
        Box::pin(async move { answer })
    }
}

/// A successful answer whose body arrives in these pieces.
pub fn answer<'a>(pieces: impl IntoIterator<Item = &'a str>) -> Answer {
    Ok(HttpSseResponse { status: 200, stream: body(pieces) })
}

pub fn body<'a>(pieces: impl IntoIterator<Item = &'a str>) -> ByteChunkStream {
    Box::pin(Pieces(pieces.into_iter().map(|piece| Bytes::copy_from_slice(piece.as_bytes())).collect()))
}

pub fn refusal(status: u16, body: &str) -> Answer {
    Err(HttpTransportError::Status(HttpStatusFailure { status, body: body.to_owned(), retry_after_ms: None }))
}

struct Pieces(VecDeque<Bytes>);

impl Stream for Pieces {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front().map(Ok))
    }
}
