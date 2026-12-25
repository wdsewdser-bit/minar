//! Recorded answers of the model APIs and how they arrive.

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_core::Stream;
use harness_providers::{ByteChunkStream, HttpSseResponse, ModelStream};
use harness_types::{ModelEvent, ProviderError};

use super::fake_transport::{answer, body, Answer};

/// A file from tests/fixtures.
pub fn recorded(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name);
    std::fs::read(&path).expect("fixture file should exist")
}

/// A successful answer whose body arrives in pieces of this size, which may cut a character in half.
pub fn in_chunks(bytes: impl Into<Vec<u8>>, size: usize) -> Answer {
    answer(bytes.into().chunks(size))
}

pub fn chunks(bytes: impl Into<Vec<u8>>, size: usize) -> ByteChunkStream {
    body(bytes.into().chunks(size))
}

/// A successful answer whose body never arrives.
pub fn silent() -> Answer {
    Ok(HttpSseResponse { status: 200, stream: silence() })
}

pub fn silence() -> ByteChunkStream {
    Box::pin(Silence)
}

/// Waits for the end of the answer.
pub async fn collect_model_events(mut stream: ModelStream) -> Vec<Result<ModelEvent, ProviderError>> {
    let mut events = Vec::new();
    while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        events.push(event);
    }
    events
}

struct Silence;

impl Stream for Silence {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Pending
    }
}
