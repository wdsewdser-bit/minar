mod handoff;
mod retries;
mod streams;

use super::hub::FINISHED_STREAM_TTL;
use super::*;
use crate::native::NativeRequest;
use crate::stream::{
    ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTimeoutConfig, HttpTransport,
    HttpTransportError, RetryNotice, RetryPolicy,
};
use crate::{BoxFuture, ModelStream, RequestBody};
use base64::Engine as _;
use bytes::Bytes;
use futures_core::Stream;
use harness_types::ProviderError;
use serde_json::{json, Value};
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

struct ScriptedTransport {
    on_post: Arc<
        dyn Fn(HttpRequestSpec, CancellationToken) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>>
            + Send
            + Sync,
    >,
}

impl HttpTransport for ScriptedTransport {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        (self.on_post)(req, cancel)
    }
}

struct ChannelBytes(mpsc::Receiver<Result<Bytes, ProviderError>>);

impl Stream for ChannelBytes {
    type Item = Result<Bytes, ProviderError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

async fn next_ev(stream: &mut ModelStream) -> Option<Result<ModelEvent, ProviderError>> {
    poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

fn idle_after(secs: u64) -> HttpTimeoutConfig {
    HttpTimeoutConfig { stream_idle_timeout: Duration::from_secs(secs), ..HttpTimeoutConfig::default() }
}

fn stream_context(client: Arc<dyn KeeperHttpClient>) -> NativeStreamContext {
    NativeStreamContext {
        session_id: "ses".into(),
        run_id: "run".into(),
        client,
        tracker: Arc::new(NativeStreamTracker::new()),
        agy_gen_id: None,
    }
}

/// Answers every request with `head` and counts them.
async fn answering_server(head: String) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            seen.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let mut buffer = [0; 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..read]);
            }
            socket.write_all(format!("HTTP/1.1 {head}\r\nconnection: close\r\n\r\n").as_bytes()).await.unwrap();
        }
    });
    (url, hits)
}

/// The n-th request gets the n-th group of chunks, later ones the last group.
/// The nth request sends the nth list of chunks; later ones repeat the last list.
fn scripted_bodies(bodies: Vec<Vec<String>>) -> (Arc<AtomicU64>, Arc<dyn HttpTransport>) {
    let attempts = Arc::new(AtomicU64::new(0));
    let attempts_cb = Arc::clone(&attempts);
    let transport = Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let n = attempts_cb.fetch_add(1, Ordering::SeqCst) as usize;
            let body = bodies[n.min(bodies.len() - 1)].clone();
            Box::pin(async move {
                let (tx, rx) = mpsc::channel(body.len());
                for chunk in body {
                    tx.send(Ok(Bytes::from(chunk))).await.unwrap();
                }
                Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
            })
        }),
    });
    (attempts, transport)
}

/// Answers the only request with the chunks that arrive on `chunks`.
fn answering_from(chunks: mpsc::Receiver<Result<Bytes, ProviderError>>) -> Arc<dyn HttpTransport> {
    let chunks = Arc::new(Mutex::new(Some(chunks)));
    Arc::new(ScriptedTransport {
        on_post: Arc::new(move |_req, _cancel| {
            let stream: ByteChunkStream = Box::pin(ChannelBytes(chunks.lock().unwrap().take().expect("single post")));
            Box::pin(async move { Ok(HttpSseResponse { status: 200, stream }) })
        }),
    })
}

/// The keeper side alone, with one open request.
fn hub_with_request(transport: Arc<dyn HttpTransport>, headers: Vec<(String, String)>) -> (HttpStreamHub, String) {
    let hub = HttpStreamHub::with_transport(transport);
    let spec = HttpRequestSpec { url: "https://upstream.test/v1".into(), headers, body: RequestBody::new(&json!({})) };
    let request = NativeRequest::new(spec, NativeDecoderSpec::Anthropic { quota_bucket_id: "test".into() });
    let id = hub.open_stream(KeeperHttpOpen::new(&request, None));
    (hub, id)
}
