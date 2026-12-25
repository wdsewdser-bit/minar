mod decode;
mod errors;
mod opening;
mod retry;
mod sse;
mod transport;

use super::*;
use crate::{BoxFuture, RequestBody};
use bytes::Bytes;
use futures_core::Stream;
use harness_types::{ModelEvent, ProviderError};
use serde_json::json;
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct VecStream(VecDeque<Result<Bytes, ProviderError>>);

impl Stream for VecStream {
    type Item = Result<Bytes, ProviderError>;
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front())
    }
}

fn transport_error(message: &str) -> ProviderError {
    ProviderError::Transport { message: message.into(), retryable: true }
}
