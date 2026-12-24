//! Keeper-hosted native HTTP SSE streams and generational AGY gateway hooks (Option C).
//!
//! Keeps upstream HTTP SSE connections alive inside the keeper process across brain hot-deploys.
//! Mid-stream handoff records the exact consumed byte offset; the new brain replays bytes
//! `0..cut_offset` silently into a fresh deterministic `SseParser` + `SseEventDecoder` and
//! resumes live streaming from `cut_offset` with zero lost or duplicated model events and
//! zero credentials serialized into the handoff manifest.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use bytes::Bytes;
use futures_core::Stream;
use harness_types::{ModelEvent, NativeItem, ProviderError, QuotaBucketId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::agy_accounts::AgyRotateOutcome;
use crate::anthropic::AnthropicStreamDecoder;
use crate::chat_completions::ChatCompletionsStreamDecoder;
use crate::gemini_native::GeminiNativeStreamDecoder;
use crate::responses::ResponsesStreamDecoder;
use crate::stream::{
    classify_http_failure, commits_output, event_contains, is_idle_timeout, is_retryable, notify_retry, ClientOptions,
    HttpRequestSpec, HttpStatusFailure, HttpTimeoutConfig, HttpTransport, HttpTransportError, ReqwestTransport,
    RetryBudget, RetryObserver, RetryPolicy, SseDecoding, SseEventDecoder, SseParser, DEFAULT_ERROR_BODY_TIMEOUT,
    DEFAULT_RESPONSE_HEADER_TIMEOUT, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
use crate::{BoxFuture, ModelStream};

/// Maximum raw SSE bytes retained in memory for deterministic mid-stream handoff replay (32 MiB).
pub const MAX_REPLAY_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const ATTACH_CHANNEL_CAPACITY: usize = 32;
/// Retain lightweight open request specs briefly after terminal frame delivery so brain-side
/// backoff retries can always call `http_reopen` without racing against active-stream eviction.
const REOPEN_SPEC_TTL: Duration = Duration::from_secs(300);
const MAX_REOPEN_SPECS: usize = 512;
/// How long a finished stream waits for its reader.
const FINISHED_STREAM_TTL: Duration = Duration::from_secs(120);
pub const NATIVE_KEEPER_BACKEND: &str = "native-keeper";
pub const KEEPER_FENCE_KIND: &str = "keeper_fence";

pub(crate) fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"))
}

fn is_keeper_fence_event(ev: &ModelEvent) -> bool {
    matches!(
        ev,
        ModelEvent::NativeItemCaptured { item }
            if item.backend == NATIVE_KEEPER_BACKEND && item.kind == KEEPER_FENCE_KIND
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeeperHttpOpen {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    pub connect_timeout_ms: u64,
    pub header_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_gen_id: Option<String>,
    /// A redirect is an error: the request must not reach another host. A keeper of an older build ignores this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_redirects: bool,
}

impl KeeperHttpOpen {
    fn new(request: &KeeperModelRequest, agy_gen_id: Option<String>) -> Self {
        let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let idle_timeout = request.timeouts.stream_idle_timeout;
        // The AGY gateway on this machine gives up by itself (Go 300 s < Node 315 s < Rust 330 s), so a gateway that
        // stays silent for longer hangs.
        let local_gateway = request.decoder.is_gemini() && is_loopback_url(&request.spec.url);
        let header_timeout = if local_gateway { idle_timeout } else { DEFAULT_RESPONSE_HEADER_TIMEOUT };
        Self {
            url: request.spec.url.clone(),
            headers: request.spec.headers.clone(),
            body: request.spec.body.clone(),
            connect_timeout_ms: millis(request.timeouts.connect_timeout),
            header_timeout_ms: millis(header_timeout),
            idle_timeout_ms: millis(idle_timeout),
            agy_gen_id,
            no_redirects: !request.follow_redirects,
        }
    }

    pub fn to_spec(&self) -> HttpRequestSpec {
        HttpRequestSpec { url: self.url.clone(), headers: self.headers.clone(), body: self.body.clone() }
    }

    pub fn timeouts(&self) -> HttpTimeoutConfig {
        HttpTimeoutConfig {
            connect_timeout: Duration::from_millis(self.connect_timeout_ms.max(1_000)),
            stream_idle_timeout: Duration::from_millis(self.idle_timeout_ms.max(1_000)),
        }
    }

    pub fn header_timeout(&self) -> Duration {
        Duration::from_millis(self.header_timeout_ms.max(1_000))
    }

    fn client_options(&self) -> ClientOptions {
        ClientOptions {
            connect_timeout: self.timeouts().connect_timeout,
            loopback: is_loopback_url(&self.url),
            follow_redirects: !self.no_redirects,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KeeperHttpFrame {
    Head {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Chunk {
        offset: u64,
        data_b64: String,
    },
    Eof {
        total_bytes: u64,
    },
    Error {
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        message: String,
        retryable: bool,
    },
    Fence {
        deploy_id: u64,
        offset: u64,
        head_received: bool,
    },
}

impl KeeperHttpFrame {
    fn from_transport_err(phase: &str, err: HttpTransportError) -> Self {
        match err {
            HttpTransportError::Status(s) => Self::Error {
                phase: phase.to_owned(),
                status: Some(s.status),
                retry_after_ms: s.retry_after_ms,
                body: Some(s.body),
                message: format!("HTTP {}", s.status),
                retryable: false,
            },
            HttpTransportError::Transport { message, retryable } => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message,
                retryable,
            },
            HttpTransportError::Cancelled => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message: "cancelled".to_owned(),
                retryable: false,
            },
        }
    }

    fn from_provider_err(phase: &str, err: ProviderError) -> Self {
        match err {
            ProviderError::Cancelled => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message: "cancelled".to_owned(),
                retryable: false,
            },
            ProviderError::Transport { message, retryable } => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message,
                retryable,
            },
            other => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message: other.to_string(),
                retryable: false,
            },
        }
    }

    fn into_retry_parts(self, is_gemini: bool) -> (ProviderError, bool, Option<u64>) {
        match self {
            Self::Error { status: Some(status), retry_after_ms, body, .. } => {
                let failure = HttpStatusFailure { status, body: body.unwrap_or_default(), retry_after_ms };
                if is_gemini {
                    crate::gemini_native::classify_gemini_http_failure(failure)
                } else {
                    classify_http_failure(failure)
                }
            }
            Self::Error { message, retryable, .. } => {
                if message == "cancelled" {
                    return (ProviderError::Cancelled, false, None);
                }
                if message == "Upstream echoed a credential; response suppressed" {
                    return (ProviderError::Protocol { message }, false, None);
                }
                (ProviderError::Transport { message, retryable }, retryable, None)
            }
            _ => (ProviderError::Protocol { message: "unexpected keeper http frame".to_owned() }, false, None),
        }
    }
}

pub trait KeeperHttpClient: Send + Sync {
    fn open(&self, req: KeeperHttpOpen) -> BoxFuture<Result<String, ProviderError>>;
    fn reopen(&self, prev_stream_id: String) -> BoxFuture<Result<String, ProviderError>>;
    fn attach(
        &self,
        stream_id: String,
        from_offset: u64,
    ) -> BoxFuture<Result<mpsc::Receiver<KeeperHttpFrame>, ProviderError>>;
    fn fence(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<bool, ProviderError>>;
    fn resume(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<(), ProviderError>>;
    fn cancel(&self, stream_id: String) -> BoxFuture<Result<(), ProviderError>>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeeperAgyGatewayInfo {
    pub url: String,
    pub port: u16,
    pub gen_id: String,
}

pub trait KeeperAgyGatewayClient: Send + Sync {
    fn ensure_gateway(
        &self,
        gateway_dir: PathBuf,
        preferred_port: Option<u16>,
    ) -> BoxFuture<Result<KeeperAgyGatewayInfo, ProviderError>>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeDecoderSpec {
    GeminiNative {
        quota_bucket_id: String,
    },
    Anthropic {
        quota_bucket_id: String,
    },
    Responses {
        quota_bucket_id: String,
        #[serde(default)]
        read_openai_cache_writes: bool,
    },
    ChatCompletions {
        quota_bucket_id: String,
    },
}

impl NativeDecoderSpec {
    pub(crate) fn build(&self) -> Box<dyn SseEventDecoder> {
        match self {
            Self::GeminiNative { quota_bucket_id } => {
                Box::new(GeminiNativeStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())))
            }
            Self::Anthropic { quota_bucket_id } => {
                Box::new(AnthropicStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())))
            }
            Self::Responses { quota_bucket_id, read_openai_cache_writes } => {
                let mut d = ResponsesStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone()));
                d.read_openai_cache_writes = *read_openai_cache_writes;
                Box::new(d)
            }
            Self::ChatCompletions { quota_bucket_id } => {
                Box::new(ChatCompletionsStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())))
            }
        }
    }

    pub fn is_gemini(&self) -> bool {
        matches!(self, Self::GeminiNative { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NativeStreamHandoff {
    pub stream_id: String,
    pub cut_offset: u64,
    pub head_received: bool,
    pub idle_timeout_ms: u64,
    pub decoder: NativeDecoderSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_spec: Option<RetryBudget>,
}

/// Tracks active keeper-hosted native streams per session so hot-deploy pre-drain can fence,
/// preserve, or resume them cleanly.
#[derive(Clone)]
struct TrackedNativeStream {
    run_id: String,
    stream_id: Arc<Mutex<String>>,
    preserved: Arc<AtomicBool>,
    client: Arc<dyn KeeperHttpClient>,
}

#[derive(Default)]
pub struct NativeStreamTracker {
    active: Mutex<HashMap<String, TrackedNativeStream>>,
}

impl NativeStreamTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        session_id: String,
        run_id: String,
        stream_id: Arc<Mutex<String>>,
        preserved: Arc<AtomicBool>,
        client: Arc<dyn KeeperHttpClient>,
    ) {
        self.active.lock().unwrap().insert(session_id, TrackedNativeStream { run_id, stream_id, preserved, client });
    }

    pub fn unregister(&self, session_id: &str, stream_id_slot: &Arc<Mutex<String>>) {
        let mut map = self.active.lock().unwrap();
        if map.get(session_id).is_some_and(|entry| Arc::ptr_eq(&entry.stream_id, stream_id_slot)) {
            map.remove(session_id);
        }
    }

    pub fn active_stream_for(&self, session_id: &str) -> Option<(String, Arc<dyn KeeperHttpClient>)> {
        let map = self.active.lock().unwrap();
        let entry = map.get(session_id)?;
        let sid = entry.stream_id.lock().unwrap().clone();
        if sid.is_empty() {
            return None;
        }
        Some((sid, Arc::clone(&entry.client)))
    }

    pub fn active_sessions(&self) -> Vec<(String, String, String, Arc<dyn KeeperHttpClient>)> {
        let map = self.active.lock().unwrap();
        map.iter()
            .filter_map(|(session_id, entry)| {
                let stream_id = entry.stream_id.lock().unwrap().clone();
                if stream_id.is_empty() {
                    return None;
                }
                Some((session_id.clone(), entry.run_id.clone(), stream_id, Arc::clone(&entry.client)))
            })
            .collect()
    }

    pub fn has_active_session(&self, session_id: &str) -> bool {
        self.active_stream_for(session_id).is_some()
    }

    pub fn preserve_session(&self, session_id: &str) -> bool {
        if let Some(entry) = self.active.lock().unwrap().get(session_id) {
            entry.preserved.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub async fn fence_session(&self, session_id: &str, deploy_id: u64) -> Result<bool, ProviderError> {
        let Some((stream_id, client)) = self.active_stream_for(session_id) else {
            return Ok(false);
        };
        client.fence(stream_id, deploy_id).await
    }

    pub async fn resume_session(&self, session_id: &str, deploy_id: u64) {
        if let Some((stream_id, client)) = self.active_stream_for(session_id) {
            let _ = client.resume(stream_id, deploy_id).await;
        }
    }

    pub async fn resume_all(&self, deploy_id: u64) {
        let items: Vec<(String, Arc<dyn KeeperHttpClient>)> = {
            let map = self.active.lock().unwrap();
            map.values()
                .filter_map(|e| {
                    let sid = e.stream_id.lock().unwrap().clone();
                    (!sid.is_empty()).then(|| (sid, Arc::clone(&e.client)))
                })
                .collect()
        };
        for (stream_id, client) in items {
            let _ = client.resume(stream_id, deploy_id).await;
        }
    }
}

#[derive(Clone)]
pub struct NativeStreamContext {
    pub session_id: String,
    pub run_id: String,
    pub client: Arc<dyn KeeperHttpClient>,
    pub tracker: Arc<NativeStreamTracker>,
    pub agy_gen_id: Option<String>,
}

tokio::task_local! {
    static ACTIVE_NATIVE_STREAM_CONTEXT: NativeStreamContext;
}

pub async fn with_native_stream_context<F: Future>(ctx: NativeStreamContext, fut: F) -> F::Output {
    ACTIVE_NATIVE_STREAM_CONTEXT.scope(ctx, fut).await
}

pub fn current_native_stream_context() -> Option<NativeStreamContext> {
    ACTIVE_NATIVE_STREAM_CONTEXT.try_with(Clone::clone).ok()
}

// ============================================================================
// Core Keeper-side HttpStreamHub (shared by keeper IPC broker & unit tests)
// ============================================================================

#[derive(Clone)]
pub struct GenRefHooks {
    pub on_acquire: Arc<dyn Fn(&str) + Send + Sync>,
    pub on_release: Arc<dyn Fn(&str) + Send + Sync>,
}

enum StreamHeadState {
    Pending,
    Ready { status: u16, headers: Vec<(String, String)> },
    Failed(KeeperHttpFrame),
}

struct StreamBufferState {
    head: StreamHeadState,
    chunks: Vec<(u64, Bytes)>,
    total_bytes: u64,
    replayable: bool,
    eof: bool,
    body_error: Option<KeeperHttpFrame>,
    attachment_gen: u64,
    fenced_deploy: Option<u64>,
}

struct ManagedHttpStream {
    open_req: KeeperHttpOpen,
    state: Mutex<StreamBufferState>,
    notify: Notify,
    cancel: CancellationToken,
    /// Set when the reader has everything or nobody will read any more: the buffer can go.
    drained: CancellationToken,
    agy_gen_id: Option<String>,
    gen_hooks: Option<GenRefHooks>,
    released_gen: AtomicBool,
}

impl ManagedHttpStream {
    /// Stops the upstream request; nobody reads the rest.
    fn give_up(&self) {
        self.cancel.cancel();
        self.drained.cancel();
        self.notify.notify_waiters();
        self.release_gen_once();
    }

    fn release_gen_once(&self) {
        if !self.released_gen.swap(true, Ordering::AcqRel) {
            if let (Some(gen_id), Some(hooks)) = (&self.agy_gen_id, &self.gen_hooks) {
                (hooks.on_release)(gen_id);
            }
        }
    }
}

impl Drop for ManagedHttpStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.release_gen_once();
    }
}

#[derive(Clone)]
pub struct HttpStreamHub {
    streams: Arc<Mutex<HashMap<String, Arc<ManagedHttpStream>>>>,
    reopen_specs: Arc<Mutex<HashMap<String, (KeeperHttpOpen, tokio::time::Instant)>>>,
    seq: Arc<AtomicU64>,
    transport_factory: Arc<dyn Fn(&KeeperHttpOpen) -> Arc<dyn HttpTransport> + Send + Sync>,
    gen_hooks: Option<GenRefHooks>,
}

impl Default for HttpStreamHub {
    fn default() -> Self {
        Self::new(None)
    }
}

fn retain_reopen_spec(
    reopen_specs: &Mutex<HashMap<String, (KeeperHttpOpen, tokio::time::Instant)>>,
    stream_id: &str,
    open_req: KeeperHttpOpen,
) {
    let now = tokio::time::Instant::now();
    let mut specs = reopen_specs.lock().unwrap();
    specs.retain(|_, (_, exp)| *exp > now);
    if specs.len() >= MAX_REOPEN_SPECS {
        if let Some(oldest_key) = specs.iter().min_by_key(|(_, (_, exp))| *exp).map(|(k, _)| k.clone()) {
            specs.remove(&oldest_key);
        }
    }
    specs.insert(stream_id.to_owned(), (open_req, now + REOPEN_SPEC_TTL));
}

impl HttpStreamHub {
    pub fn new(gen_hooks: Option<GenRefHooks>) -> Self {
        let clients: Mutex<HashMap<ClientOptions, reqwest::Client>> = Mutex::new(HashMap::new());
        Self {
            streams: Arc::new(Mutex::new(HashMap::new())),
            reopen_specs: Arc::new(Mutex::new(HashMap::new())),
            seq: Arc::new(AtomicU64::new(1)),
            transport_factory: Arc::new(move |req| {
                let options = req.client_options();
                let client = clients.lock().unwrap().entry(options).or_insert_with(|| options.build()).clone();
                Arc::new(
                    ReqwestTransport::with_client(client)
                        .with_response_timeouts(req.header_timeout(), DEFAULT_ERROR_BODY_TIMEOUT),
                )
            }),
            gen_hooks,
        }
    }

    pub fn with_transport(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            streams: Arc::new(Mutex::new(HashMap::new())),
            reopen_specs: Arc::new(Mutex::new(HashMap::new())),
            seq: Arc::new(AtomicU64::new(1)),
            transport_factory: Arc::new(move |_| Arc::clone(&transport)),
            gen_hooks: None,
        }
    }

    pub fn active_count(&self) -> usize {
        self.streams.lock().unwrap().len()
    }

    pub fn open_stream(&self, req: KeeperHttpOpen) -> String {
        let id = format!("khttp-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        if let (Some(gen_id), Some(hooks)) = (&req.agy_gen_id, &self.gen_hooks) {
            (hooks.on_acquire)(gen_id);
        }
        let cancel = CancellationToken::new();
        let entry = Arc::new(ManagedHttpStream {
            agy_gen_id: req.agy_gen_id.clone(),
            gen_hooks: self.gen_hooks.clone(),
            open_req: req.clone(),
            state: Mutex::new(StreamBufferState {
                head: StreamHeadState::Pending,
                chunks: Vec::new(),
                total_bytes: 0,
                replayable: true,
                eof: false,
                body_error: None,
                attachment_gen: 0,
                fenced_deploy: None,
            }),
            notify: Notify::new(),
            cancel: cancel.clone(),
            drained: CancellationToken::new(),
            released_gen: AtomicBool::new(false),
        });
        self.streams.lock().unwrap().insert(id.clone(), Arc::clone(&entry));

        let transport = (self.transport_factory)(&req);
        let idle_timeout = Duration::from_millis(req.idle_timeout_ms.max(1_000));
        let spec = req.to_spec();
        let secrets = spec.secrets();
        let streams_map = Arc::clone(&self.streams);
        let stream_id = id.clone();

        tokio::spawn(async move {
            let mut secret_scanner = if secrets.is_empty() { None } else { Some((SseParser::new(), secrets)) };
            match transport.post_sse(spec, cancel.clone()).await {
                Ok(mut resp) => {
                    {
                        let mut st = entry.state.lock().unwrap();
                        st.head = StreamHeadState::Ready { status: resp.status, headers: Vec::new() };
                    }
                    entry.notify.notify_waiters();

                    loop {
                        let next = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let mut st = entry.state.lock().unwrap();
                                st.body_error = Some(KeeperHttpFrame::Error {
                                    phase: "body".to_owned(),
                                    status: None,
                                    retry_after_ms: None,
                                    body: None,
                                    message: "cancelled".to_owned(),
                                    retryable: false,
                                });
                                entry.notify.notify_waiters();
                                break;
                            }
                            _ = tokio::time::sleep(idle_timeout) => {
                                let mut st = entry.state.lock().unwrap();
                                st.body_error = Some(KeeperHttpFrame::Error {
                                    phase: "body".to_owned(),
                                    status: None,
                                    retry_after_ms: None,
                                    body: None,
                                    message: format!("SSE stream idle timeout after {}s", idle_timeout.as_secs()),
                                    retryable: true,
                                });
                                entry.notify.notify_waiters();
                                break;
                            }
                            item = futures_util_next(&mut resp.stream) => item,
                        };

                        match next {
                            Some(Ok(bytes)) => {
                                if bytes.is_empty() {
                                    continue;
                                }
                                if let Some((parser, secrets)) = secret_scanner.as_mut() {
                                    if let Ok(events) = parser.push_bytes(&bytes) {
                                        let leaked =
                                            events.iter().any(|ev| secrets.iter().any(|key| event_contains(ev, key)));
                                        if leaked {
                                            let mut st = entry.state.lock().unwrap();
                                            st.body_error = Some(KeeperHttpFrame::Error {
                                                phase: "body".to_owned(),
                                                status: None,
                                                retry_after_ms: None,
                                                body: None,
                                                message: "Upstream echoed a credential; response suppressed".to_owned(),
                                                retryable: false,
                                            });
                                            entry.notify.notify_waiters();
                                            break;
                                        }
                                    }
                                }
                                let mut st = entry.state.lock().unwrap();
                                let offset = st.total_bytes;
                                st.total_bytes = st.total_bytes.saturating_add(bytes.len() as u64);
                                if st.total_bytes as usize > MAX_REPLAY_BUFFER_BYTES {
                                    st.replayable = false;
                                }
                                st.chunks.push((offset, bytes));
                                entry.notify.notify_waiters();
                            }
                            Some(Err(err)) => {
                                let mut st = entry.state.lock().unwrap();
                                st.body_error = Some(KeeperHttpFrame::from_provider_err("body", err));
                                entry.notify.notify_waiters();
                                break;
                            }
                            None => {
                                let mut st = entry.state.lock().unwrap();
                                st.eof = true;
                                entry.notify.notify_waiters();
                                break;
                            }
                        }
                    }
                }
                Err(err) => {
                    let mut st = entry.state.lock().unwrap();
                    st.head = StreamHeadState::Failed(KeeperHttpFrame::from_transport_err("head", err));
                    entry.notify.notify_waiters();
                }
            }

            // Release AGY generation refcount as soon as the upstream HTTP connection finishes.
            entry.release_gen_once();

            // Keep the finished stream for a while: after a hot switch the new server still reads it.
            let _ = tokio::time::timeout(FINISHED_STREAM_TTL, entry.drained.cancelled()).await;
            streams_map.lock().unwrap().remove(&stream_id);
        });

        id
    }

    pub fn reopen_stream(&self, prev_stream_id: &str) -> Result<String, ProviderError> {
        let req = {
            let active_req = self.streams.lock().unwrap().get(prev_stream_id).map(|prev| prev.open_req.clone());
            if let Some(req) = active_req {
                self.reopen_specs.lock().unwrap().remove(prev_stream_id);
                req
            } else {
                let now = tokio::time::Instant::now();
                let mut specs = self.reopen_specs.lock().unwrap();
                specs.retain(|_, (_, exp)| *exp > now);
                specs.remove(prev_stream_id).map(|(req, _)| req).ok_or_else(|| ProviderError::Transport {
                    message: format!("keeper http stream {prev_stream_id} not found for reopen"),
                    retryable: false,
                })?
            }
        };
        Ok(self.open_stream(req))
    }

    pub fn attach_stream(
        &self,
        stream_id: &str,
        from_offset: u64,
    ) -> Result<mpsc::Receiver<KeeperHttpFrame>, ProviderError> {
        let entry = self.streams.lock().unwrap().get(stream_id).cloned().ok_or_else(|| ProviderError::Transport {
            message: format!("keeper http stream {stream_id} not found"),
            retryable: false,
        })?;

        let my_gen = {
            let mut st = entry.state.lock().unwrap();
            st.attachment_gen += 1;
            // New attachment clears any fence intended for the previous attachment.
            st.fenced_deploy = None;
            st.attachment_gen
        };
        entry.notify.notify_waiters();

        let (tx, rx) = mpsc::channel(ATTACH_CHANNEL_CAPACITY);
        let streams_map = Arc::clone(&self.streams);
        let reopen_specs = Arc::clone(&self.reopen_specs);
        let sid = stream_id.to_owned();

        tokio::spawn(async move {
            let mut head_sent = false;
            let mut cursor = from_offset;
            let mut fenced_emitted: Option<u64> = None;

            loop {
                let notified = entry.notify.notified();
                let next_frame: Option<(KeeperHttpFrame, bool)> = {
                    let st = entry.state.lock().unwrap();
                    if st.attachment_gen != my_gen {
                        break;
                    }
                    if !head_sent {
                        match &st.head {
                            StreamHeadState::Ready { status, headers } => {
                                head_sent = true;
                                Some((KeeperHttpFrame::Head { status: *status, headers: headers.clone() }, false))
                            }
                            StreamHeadState::Failed(err) => {
                                entry.drained.cancel();
                                Some((err.clone(), true))
                            }
                            StreamHeadState::Pending => {
                                if let Some(deploy_id) = st.fenced_deploy {
                                    if fenced_emitted != Some(deploy_id) {
                                        fenced_emitted = Some(deploy_id);
                                        Some((
                                            KeeperHttpFrame::Fence { deploy_id, offset: 0, head_received: false },
                                            false,
                                        ))
                                    } else {
                                        None
                                    }
                                } else {
                                    fenced_emitted = None;
                                    None
                                }
                            }
                        }
                    } else if let Some(deploy_id) = st.fenced_deploy {
                        if fenced_emitted != Some(deploy_id) {
                            fenced_emitted = Some(deploy_id);
                            Some((KeeperHttpFrame::Fence { deploy_id, offset: cursor, head_received: true }, false))
                        } else {
                            None
                        }
                    } else {
                        fenced_emitted = None;
                        // Find next unread byte slice starting at `cursor`.
                        let mut found = None;
                        for (start, bytes) in &st.chunks {
                            let end = start.saturating_add(bytes.len() as u64);
                            if end > cursor {
                                let skip = cursor.saturating_sub(*start) as usize;
                                let slice = &bytes[skip..];
                                let b64 = base64::engine::general_purpose::STANDARD.encode(slice);
                                let off = cursor;
                                cursor = end;
                                found = Some((KeeperHttpFrame::Chunk { offset: off, data_b64: b64 }, false));
                                break;
                            }
                        }
                        if found.is_some() {
                            found
                        } else if st.eof {
                            entry.drained.cancel();
                            Some((KeeperHttpFrame::Eof { total_bytes: st.total_bytes }, true))
                        } else if let Some(err) = st.body_error.clone() {
                            entry.drained.cancel();
                            Some((err, true))
                        } else {
                            None
                        }
                    }
                };

                if let Some((frame, terminal)) = next_frame {
                    if terminal {
                        // Retain lightweight open spec BEFORE delivering the terminal frame so
                        // brain-side backoff retries can call `reopen_stream` without racing
                        // against immediate eviction of the heavy chunk buffer from `streams_map`.
                        retain_reopen_spec(&reopen_specs, &sid, entry.open_req.clone());
                    }
                    if tx.send(frame).await.is_err() {
                        break;
                    }
                    if terminal {
                        entry.notify.notify_waiters();
                        // Heavy chunk buffer is safe to evict immediately once terminal frame is delivered.
                        streams_map.lock().unwrap().remove(&sid);
                        break;
                    }
                } else {
                    notified.await;
                }
            }
        });

        Ok(rx)
    }

    pub fn fence_stream(&self, stream_id: &str, deploy_id: u64) -> Result<bool, ProviderError> {
        let Some(entry) = self.streams.lock().unwrap().get(stream_id).cloned() else {
            return Ok(false);
        };
        let fenced = {
            let mut st = entry.state.lock().unwrap();
            if !st.replayable || entry.drained.is_cancelled() {
                false
            } else {
                st.fenced_deploy = Some(deploy_id);
                true
            }
        };
        if fenced {
            entry.notify.notify_waiters();
        }
        Ok(fenced)
    }

    pub fn resume_stream(&self, stream_id: &str, deploy_id: u64) {
        if let Some(entry) = self.streams.lock().unwrap().get(stream_id).cloned() {
            let mut st = entry.state.lock().unwrap();
            if st.fenced_deploy == Some(deploy_id) {
                st.fenced_deploy = None;
                drop(st);
                entry.notify.notify_waiters();
            }
        }
    }

    pub fn cancel_stream(&self, stream_id: &str) {
        self.reopen_specs.lock().unwrap().remove(stream_id);
        let entry = self.streams.lock().unwrap().remove(stream_id);
        if let Some(entry) = entry {
            entry.give_up();
        }
    }

    pub fn cancel_all(&self) {
        self.reopen_specs.lock().unwrap().clear();
        let entries: Vec<Arc<ManagedHttpStream>> =
            self.streams.lock().unwrap().drain().map(|(_, entry)| entry).collect();
        for entry in entries {
            entry.give_up();
        }
    }
}

impl KeeperHttpClient for HttpStreamHub {
    fn open(&self, req: KeeperHttpOpen) -> BoxFuture<Result<String, ProviderError>> {
        let id = self.open_stream(req);
        Box::pin(async move { Ok(id) })
    }

    fn reopen(&self, prev_stream_id: String) -> BoxFuture<Result<String, ProviderError>> {
        let res = self.reopen_stream(&prev_stream_id);
        Box::pin(async move { res })
    }

    fn attach(
        &self,
        stream_id: String,
        from_offset: u64,
    ) -> BoxFuture<Result<mpsc::Receiver<KeeperHttpFrame>, ProviderError>> {
        let res = self.attach_stream(&stream_id, from_offset);
        Box::pin(async move { res })
    }

    fn fence(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<bool, ProviderError>> {
        let res = self.fence_stream(&stream_id, deploy_id);
        Box::pin(async move { res })
    }

    fn resume(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<(), ProviderError>> {
        self.resume_stream(&stream_id, deploy_id);
        Box::pin(async move { Ok(()) })
    }

    fn cancel(&self, stream_id: String) -> BoxFuture<Result<(), ProviderError>> {
        self.cancel_stream(&stream_id);
        Box::pin(async move { Ok(()) })
    }
}

async fn futures_util_next(stream: &mut crate::stream::ByteChunkStream) -> Option<Result<Bytes, ProviderError>> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

// ============================================================================
// Brain-side KeeperModelStream (non-blocking open, exact byte-offset replay)
// ============================================================================

enum KeeperStreamPhase {
    AwaitingHead {
        attempt_started: tokio::time::Instant,
    },
    Replaying {
        target_offset: u64,
        replayed_offset: u64,
    },
    Streaming {
        consumed_offset: u64,
    },
    SleepingRetry {
        sleep: Pin<Box<tokio::time::Sleep>>,
    },
    Reopening {
        fut: BoxFuture<Result<AttachedStream, ProviderError>>,
    },
    /// 先交出同一批里已解出的事件，再报错 / Hand out the events already decoded from the same batch, then the error.
    Failed {
        err: Option<ProviderError>,
    },
    Done,
}

struct KeeperStreamRegistration {
    session_id: String,
    tracker: Arc<NativeStreamTracker>,
    stream_id_slot: Arc<Mutex<String>>,
}

struct AgyAccountRotator {
    accounts: Arc<crate::agy_accounts::AgyAccountSession>,
    current_key: String,
    attempted: std::collections::HashSet<String>,
    base_open: KeeperHttpOpen,
}

struct KeeperModelStream {
    client: Arc<dyn KeeperHttpClient>,
    stream_id: String,
    stream_id_slot: Arc<Mutex<String>>,
    preserved: Arc<AtomicBool>,
    registration: Option<KeeperStreamRegistration>,
    rx: mpsc::Receiver<KeeperHttpFrame>,
    cancel: CancellationToken,
    cancel_fut: Pin<Box<WaitForCancellationFutureOwned>>,
    idle_timeout_ms: u64,
    decoder_spec: NativeDecoderSpec,
    budget: RetryBudget,
    retry_observer: Option<RetryObserver>,
    agy_rotator: Option<AgyAccountRotator>,
    decoding: SseDecoding<Box<dyn SseEventDecoder>>,
    pending_events: VecDeque<ModelEvent>,
    /// Something other than metadata went out, so the request must not be sent again here.
    committed: bool,
    phase: KeeperStreamPhase,
}

impl Drop for KeeperModelStream {
    fn drop(&mut self) {
        if let Some(reg) = self.registration.take() {
            reg.tracker.unregister(&reg.session_id, &reg.stream_id_slot);
        }
        if !self.preserved.load(Ordering::Acquire) {
            cancel_in_background(&self.client, std::mem::take(&mut self.stream_id));
        }
    }
}

fn cancel_in_background(client: &Arc<dyn KeeperHttpClient>, stream_id: String) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    if !stream_id.is_empty() {
        let client = Arc::clone(client);
        runtime.spawn(async move {
            let _ = client.cancel(stream_id).await;
        });
    }
}

enum StreamRequest {
    Open(KeeperHttpOpen),
    /// Send the request of this stream again; the keeper still has it, credentials included.
    Reopen(String),
}

type AttachedStream = (String, mpsc::Receiver<KeeperHttpFrame>);

/// A stream that exists in the keeper but has no owner yet; dropping it cancels the request.
struct UnclaimedStream {
    client: Arc<dyn KeeperHttpClient>,
    id: String,
}

impl Drop for UnclaimedStream {
    fn drop(&mut self) {
        cancel_in_background(&self.client, std::mem::take(&mut self.id));
    }
}

/// Starts a request in the keeper and attaches to it. `previous` is given up once the new one exists.
///
/// The keeper reads an answer to its end even when nobody listens, and that output is paid for. So the work runs in
/// its own task: a caller that gives up halfway cannot leave a stream behind whose id it never learned.
fn open_and_attach(
    client: Arc<dyn KeeperHttpClient>,
    request: StreamRequest,
    previous: Option<String>,
) -> BoxFuture<Result<AttachedStream, ProviderError>> {
    let (answer, attached) = oneshot::channel();
    tokio::spawn(async move {
        let result = async {
            let id = match request {
                StreamRequest::Open(open) => client.open(open).await?,
                StreamRequest::Reopen(previous) => client.reopen(previous).await?,
            };
            let opened = UnclaimedStream { client: Arc::clone(&client), id };
            if let Some(previous) = previous {
                let _ = client.cancel(previous).await;
            }
            let rx = client.attach(opened.id.clone(), 0).await?;
            Ok::<_, ProviderError>((opened, rx))
        };
        let _ = answer.send(result.await);
    });
    Box::pin(async move {
        let gone =
            || ProviderError::Transport { message: "keeper http open was interrupted".to_owned(), retryable: true };
        let (mut opened, rx) = attached.await.map_err(|_| gone())??;
        Ok((std::mem::take(&mut opened.id), rx))
    })
}

/// The request as one AGY account sends it.
fn open_as_account(base: &KeeperHttpOpen, slot: &str) -> KeeperHttpOpen {
    const ACCOUNT_HEADER: &str = "x-harness-agy-account";
    let mut open = base.clone();
    open.headers.retain(|(name, _)| !name.eq_ignore_ascii_case(ACCOUNT_HEADER));
    open.headers.push((ACCOUNT_HEADER.to_owned(), slot.to_owned()));
    open
}

impl KeeperModelStream {
    fn build_fence_event(&self, deploy_id: u64, cut_offset: u64, head_received: bool) -> ModelEvent {
        let handoff = NativeStreamHandoff {
            stream_id: self.stream_id.clone(),
            cut_offset,
            head_received,
            idle_timeout_ms: self.idle_timeout_ms,
            decoder: self.decoder_spec.clone(),
            retry_spec: Some(self.budget.clone()),
        };
        ModelEvent::NativeItemCaptured {
            item: NativeItem {
                backend: NATIVE_KEEPER_BACKEND.to_owned(),
                kind: KEEPER_FENCE_KIND.to_owned(),
                payload: json!({
                    "deploy_id": deploy_id,
                    "native": handoff,
                }),
            },
        }
    }

    fn process_bytes(&mut self, bytes: &[u8], emit: bool) -> Result<(), ProviderError> {
        if emit {
            self.decoding.push(bytes, &mut self.pending_events)
        } else {
            self.decoding.push(bytes, &mut VecDeque::new())
        }
    }

    /// The answer broke off. While nothing of it was used this is like a refused request; after that only the turn
    /// can decide, because it has to drop the partial output first.
    fn handle_stream_failure(
        &mut self,
        err: ProviderError,
        retryable: bool,
        retry_after_ms: Option<u64>,
        attempt_started: Option<tokio::time::Instant>,
    ) {
        let used = self.committed || self.pending_events.iter().any(commits_output);
        let outcome = if used || is_idle_timeout(&err) {
            Err(err)
        } else {
            self.handle_retryable_failure(err, retryable, retry_after_ms, attempt_started)
        };
        if let Err(err) = outcome {
            self.phase = KeeperStreamPhase::Failed { err: Some(err) };
        }
    }

    fn handle_decode_failure(&mut self, err: ProviderError) {
        let retryable = is_retryable(&err);
        self.handle_stream_failure(err, retryable, None, None);
    }

    fn handle_head_error(
        &mut self,
        frame: KeeperHttpFrame,
        attempt_started: tokio::time::Instant,
    ) -> Result<(), ProviderError> {
        let (mapped, retryable, retry_after_ms) = frame.into_retry_parts(self.decoder_spec.is_gemini());
        self.handle_retryable_failure(mapped, retryable, retry_after_ms, Some(attempt_started))
    }

    fn handle_retryable_failure(
        &mut self,
        mapped: ProviderError,
        retryable: bool,
        retry_after_ms: Option<u64>,
        attempt_started: Option<tokio::time::Instant>,
    ) -> Result<(), ProviderError> {
        if let Some(rotator) = &mut self.agy_rotator {
            let outcome = match &mapped {
                // The gateway itself is busy: another account would not help, a normal retry does.
                ProviderError::RateLimited { message, .. } if message.contains("[BUSY]") => None,
                ProviderError::RateLimited { message, retry_after_ms } => {
                    let now = chrono::Utc::now().timestamp_millis();
                    let reset_at_ms = crate::quota_reset::quota_reset_from_message(message, now)
                        .or_else(|| retry_after_ms.map(|ms| now.saturating_add(ms.min(i64::MAX as u64) as i64)));
                    Some(rotator.accounts.handle_rate_limit(&rotator.current_key, reset_at_ms, message))
                }
                ProviderError::AuthRequired { message } => {
                    Some(rotator.accounts.handle_auth_failure(&rotator.current_key, message))
                }
                _ => None,
            };
            match outcome {
                Some(AgyRotateOutcome::Rotated(next)) if rotator.attempted.insert(next.key.clone()) => {
                    rotator.current_key = next.key;
                    let request = StreamRequest::Open(open_as_account(&rotator.base_open, &next.slot));
                    self.budget.reset();
                    self.pending_events.clear();
                    self.phase = KeeperStreamPhase::Reopening { fut: self.replace_stream(request) };
                    return Ok(());
                }
                Some(AgyRotateOutcome::Rotated(_)) => return Err(mapped),
                Some(AgyRotateOutcome::NoAlternate(err)) => return Err(err),
                None => {}
            }
        }
        let waited = attempt_started.map(|started| started.elapsed());
        let (notice, delay) = self.budget.next(mapped, retryable, retry_after_ms, waited)?;
        if let Some(obs) = &self.retry_observer {
            obs(notice);
        } else {
            notify_retry(notice);
        }
        self.pending_events.clear();
        self.phase = KeeperStreamPhase::SleepingRetry { sleep: Box::pin(tokio::time::sleep(delay)) };
        Ok(())
    }

    fn replace_stream(&self, request: StreamRequest) -> BoxFuture<Result<AttachedStream, ProviderError>> {
        open_and_attach(Arc::clone(&self.client), request, Some(self.stream_id.clone()))
    }
}

impl Stream for KeeperModelStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(ev) = this.pending_events.pop_front() {
                this.committed |= !is_keeper_fence_event(&ev) && commits_output(&ev);
                return Poll::Ready(Some(Ok(ev)));
            }
            // Poll cancel_fut so cancellation always registers a waker and wakes promptly
            // even while sleeping in retry backoff or awaiting upstream headers/chunks.
            if this.cancel.is_cancelled() || this.cancel_fut.as_mut().poll(cx).is_ready() {
                this.phase = KeeperStreamPhase::Done;
                return Poll::Ready(Some(Err(ProviderError::Cancelled)));
            }

            match &mut this.phase {
                KeeperStreamPhase::Done => return Poll::Ready(None),
                KeeperStreamPhase::Failed { err } => {
                    let err = err.take();
                    this.phase = KeeperStreamPhase::Done;
                    return Poll::Ready(err.map(Err));
                }
                KeeperStreamPhase::SleepingRetry { sleep } => match sleep.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => {
                        let request = StreamRequest::Reopen(this.stream_id.clone());
                        this.phase = KeeperStreamPhase::Reopening { fut: this.replace_stream(request) };
                    }
                },
                KeeperStreamPhase::Reopening { fut } => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok((new_id, new_rx))) => {
                        this.stream_id = new_id.clone();
                        *this.stream_id_slot.lock().unwrap() = new_id;
                        this.rx = new_rx;
                        this.decoding.restart(this.decoder_spec.build());
                        this.phase = KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() };
                    }
                    Poll::Ready(Err(err)) => {
                        this.phase = KeeperStreamPhase::Done;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                KeeperStreamPhase::AwaitingHead { attempt_started } => {
                    let started = *attempt_started;
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            let err = ProviderError::Transport {
                                message: "keeper http attachment closed before response headers".to_owned(),
                                retryable: true,
                            };
                            this.handle_stream_failure(err, true, None, Some(started));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { status, headers })) => {
                            if (200..300).contains(&status) {
                                if let Some(rotator) = &this.agy_rotator {
                                    rotator.accounts.record_success(&rotator.current_key);
                                }
                                this.phase = KeeperStreamPhase::Streaming { consumed_offset: 0 };
                            } else {
                                let retry_after_hdr = headers
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                                    .map(|(_, v)| v.as_str());
                                let retry_after_ms_hdr = headers
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case("retry-after-ms"))
                                    .map(|(_, v)| v.as_str());
                                let retry_after = crate::stream::parse_retry_after_ms(
                                    retry_after_hdr,
                                    retry_after_ms_hdr,
                                    SystemTime::now(),
                                );
                                let (mapped, _, _) = classify_http_failure(HttpStatusFailure {
                                    status,
                                    retry_after_ms: retry_after,
                                    body: String::new(),
                                });
                                this.phase = KeeperStreamPhase::Done;
                                return Poll::Ready(Some(Err(mapped)));
                            }
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received })) => {
                            let ev = this.build_fence_event(deploy_id, offset, head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            if let Err(err) = this.handle_head_error(err_frame, started) {
                                this.phase = KeeperStreamPhase::Done;
                                return Poll::Ready(Some(Err(err)));
                            }
                        }
                        Poll::Ready(Some(_)) => {}
                    }
                }
                KeeperStreamPhase::Replaying { target_offset, replayed_offset } => {
                    let target = *target_offset;
                    let current = *replayed_offset;
                    if current >= target {
                        this.phase = KeeperStreamPhase::Streaming { consumed_offset: current };
                        continue;
                    }
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            this.phase = KeeperStreamPhase::Done;
                            return Poll::Ready(Some(Err(ProviderError::Transport {
                                message: "keeper http attachment closed during handoff replay".to_owned(),
                                retryable: false,
                            })));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {
                            // Expected first frame from attach(stream_id, 0); head was already validated.
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Chunk { offset, data_b64 })) => {
                            let bytes = match base64::engine::general_purpose::STANDARD.decode(&data_b64) {
                                Ok(b) => b,
                                Err(e) => {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(ProviderError::Protocol {
                                        message: format!("invalid keeper http base64 chunk: {e}"),
                                    })));
                                }
                            };
                            let end = offset.saturating_add(bytes.len() as u64);
                            if end <= target {
                                if let Err(err) = this.process_bytes(&bytes, false) {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(err)));
                                }
                                if end == target {
                                    this.phase = KeeperStreamPhase::Streaming { consumed_offset: end };
                                } else {
                                    this.phase =
                                        KeeperStreamPhase::Replaying { target_offset: target, replayed_offset: end };
                                }
                            } else {
                                // Chunk straddles `target`: replay prefix silently, emit suffix live.
                                let split = target.saturating_sub(offset) as usize;
                                if split > 0 {
                                    if let Err(err) = this.process_bytes(&bytes[..split], false) {
                                        this.phase = KeeperStreamPhase::Done;
                                        return Poll::Ready(Some(Err(err)));
                                    }
                                }
                                this.phase = match this.process_bytes(&bytes[split..], true) {
                                    Ok(()) => KeeperStreamPhase::Streaming { consumed_offset: end },
                                    Err(err) => KeeperStreamPhase::Failed { err: Some(err) },
                                };
                            }
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received })) => {
                            let ev = this.build_fence_event(deploy_id, offset, head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Eof { .. })) => {
                            // Stream reached EOF exactly at cut_offset before we transitioned.
                            this.phase = match this.decoding.finish(&mut this.pending_events) {
                                Ok(()) => KeeperStreamPhase::Done,
                                Err(err) => KeeperStreamPhase::Failed { err: Some(err) },
                            };
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            let (mapped, _, _) = err_frame.into_retry_parts(this.decoder_spec.is_gemini());
                            this.phase = KeeperStreamPhase::Done;
                            return Poll::Ready(Some(Err(mapped)));
                        }
                    }
                }
                KeeperStreamPhase::Streaming { consumed_offset } => {
                    let cur_off = *consumed_offset;
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            let err = ProviderError::Transport {
                                message: "keeper http attachment closed unexpectedly".to_owned(),
                                retryable: true,
                            };
                            this.handle_stream_failure(err, true, None, None);
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {}
                        Poll::Ready(Some(KeeperHttpFrame::Chunk { offset, data_b64 })) => {
                            let bytes = match base64::engine::general_purpose::STANDARD.decode(&data_b64) {
                                Ok(b) => b,
                                Err(e) => {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(ProviderError::Protocol {
                                        message: format!("invalid keeper http base64 chunk: {e}"),
                                    })));
                                }
                            };
                            let end = offset.saturating_add(bytes.len() as u64);
                            if let Err(err) = this.process_bytes(&bytes, true) {
                                this.handle_decode_failure(err);
                                continue;
                            }
                            this.phase = KeeperStreamPhase::Streaming { consumed_offset: end.max(cur_off) };
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received })) => {
                            let ev = this.build_fence_event(deploy_id, offset.max(cur_off), head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Eof { .. })) => {
                            match this.decoding.finish(&mut this.pending_events) {
                                Ok(()) => this.phase = KeeperStreamPhase::Done,
                                Err(err) => this.handle_decode_failure(err),
                            }
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            let (mapped, retryable, retry_after_ms) =
                                err_frame.into_retry_parts(this.decoder_spec.is_gemini());
                            this.handle_stream_failure(mapped, retryable, retry_after_ms, None);
                        }
                    }
                }
            }
        }
    }
}

/// One model request for the keeper: what to send and how to read, wait for and retry the answer.
pub struct KeeperModelRequest {
    pub spec: HttpRequestSpec,
    pub decoder: NativeDecoderSpec,
    pub timeouts: HttpTimeoutConfig,
    pub retry_policy: RetryPolicy,
    /// The longest wait for response headers over all attempts.
    pub max_header_wait: Duration,
    /// Off: a redirect is an error, so that the request cannot reach another host.
    pub follow_redirects: bool,
    /// Another AGY account takes over when this one is used up.
    pub agy_accounts: Option<Arc<crate::agy_accounts::AgyAccountSession>>,
    pub retry_observer: Option<RetryObserver>,
}

impl KeeperModelRequest {
    pub fn new(spec: HttpRequestSpec, decoder: NativeDecoderSpec) -> Self {
        Self {
            spec,
            decoder,
            timeouts: HttpTimeoutConfig::default(),
            retry_policy: RetryPolicy::default(),
            max_header_wait: MAX_HEADER_TIMEOUT_RETRY_TOTAL,
            follow_redirects: true,
            agy_accounts: None,
            retry_observer: None,
        }
    }
}

/// Open a new keeper-hosted native model stream (non-blocking: returns immediately before
/// upstream response headers arrive, so the turn is fenceable even during long TTFT waits).
pub async fn open_keeper_model_stream(
    ctx: NativeStreamContext,
    request: KeeperModelRequest,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    let base_open = KeeperHttpOpen::new(&request, ctx.agy_gen_id.clone());
    let KeeperModelRequest {
        spec,
        decoder: decoder_spec,
        timeouts,
        retry_policy,
        max_header_wait,
        agy_accounts,
        retry_observer,
        ..
    } = request;
    let decoding = SseDecoding::new(decoder_spec.build(), Some(spec.secrets()));
    let (open, agy_rotator) = if let Some(accounts) = agy_accounts {
        if let Some(account) = accounts.select_account()? {
            let open = open_as_account(&base_open, &account.slot);
            let mut attempted = std::collections::HashSet::new();
            attempted.insert(account.key.clone());
            (open, Some(AgyAccountRotator { accounts, current_key: account.key, attempted, base_open }))
        } else {
            (base_open, None)
        }
    } else {
        (base_open, None)
    };
    let (stream_id, rx) = open_and_attach(Arc::clone(&ctx.client), StreamRequest::Open(open), None).await?;
    let stream_id_slot = Arc::new(Mutex::new(stream_id.clone()));
    let preserved = Arc::new(AtomicBool::new(false));
    ctx.tracker.register(
        ctx.session_id.clone(),
        ctx.run_id.clone(),
        Arc::clone(&stream_id_slot),
        Arc::clone(&preserved),
        Arc::clone(&ctx.client),
    );
    let cancel_fut = Box::pin(cancel.clone().cancelled_owned());
    Ok(Box::pin(KeeperModelStream {
        client: ctx.client,
        stream_id,
        stream_id_slot: Arc::clone(&stream_id_slot),
        preserved,
        registration: Some(KeeperStreamRegistration {
            session_id: ctx.session_id,
            tracker: ctx.tracker,
            stream_id_slot,
        }),
        rx,
        cancel,
        cancel_fut,
        idle_timeout_ms: timeouts.stream_idle_timeout.as_millis().min(u64::MAX as u128) as u64,
        decoder_spec,
        budget: RetryBudget::new(retry_policy, max_header_wait),
        retry_observer,
        agy_rotator,
        decoding,
        pending_events: VecDeque::new(),
        committed: false,
        phase: KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() },
    }))
}

/// Resume a keeper-hosted native model stream on the new brain after hot-deploy handoff.
pub async fn resume_keeper_model_stream(
    ctx: NativeStreamContext,
    handoff: NativeStreamHandoff,
    retry_observer: Option<RetryObserver>,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    let rx = ctx.client.attach(handoff.stream_id.clone(), 0).await?;
    let stream_id_slot = Arc::new(Mutex::new(handoff.stream_id.clone()));
    let preserved = Arc::new(AtomicBool::new(false));
    ctx.tracker.register(
        ctx.session_id.clone(),
        ctx.run_id.clone(),
        Arc::clone(&stream_id_slot),
        Arc::clone(&preserved),
        Arc::clone(&ctx.client),
    );
    let decoding = SseDecoding::new(handoff.decoder.build(), None);
    let phase = if !handoff.head_received {
        KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() }
    } else if handoff.cut_offset == 0 {
        KeeperStreamPhase::Streaming { consumed_offset: 0 }
    } else {
        KeeperStreamPhase::Replaying { target_offset: handoff.cut_offset, replayed_offset: 0 }
    };
    // An older server sent none once the headers were there.
    let budget = handoff.retry_spec.unwrap_or_else(|| {
        let header_timeouts = if handoff.decoder.is_gemini() {
            crate::gemini_native::MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL
        } else {
            MAX_HEADER_TIMEOUT_RETRY_TOTAL
        };
        RetryBudget::new(RetryPolicy::default(), header_timeouts)
    });
    let cancel_fut = Box::pin(cancel.clone().cancelled_owned());
    Ok(Box::pin(KeeperModelStream {
        client: ctx.client,
        stream_id: handoff.stream_id,
        stream_id_slot: Arc::clone(&stream_id_slot),
        preserved,
        registration: Some(KeeperStreamRegistration {
            session_id: ctx.session_id,
            tracker: ctx.tracker,
            stream_id_slot,
        }),
        rx,
        cancel,
        cancel_fut,
        idle_timeout_ms: handoff.idle_timeout_ms,
        decoder_spec: handoff.decoder,
        budget,
        retry_observer,
        agy_rotator: None,
        decoding,
        pending_events: VecDeque::new(),
        committed: handoff.head_received && handoff.cut_offset > 0,
        phase,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{ByteChunkStream, HttpSseResponse, RetryNotice};
    use std::future::poll_fn;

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

    #[tokio::test(start_paused = true)]
    async fn a_finished_stream_is_freed_as_soon_as_it_was_read() {
        let (_, transport) = scripted_bodies(vec![vec!["data: {}\n\n".into()]]);
        let hub = HttpStreamHub::with_transport(transport);
        let spec = HttpRequestSpec { url: "https://upstream.test/v1".into(), headers: vec![], body: json!({}) };
        let request = KeeperModelRequest::new(spec, NativeDecoderSpec::Anthropic { quota_bucket_id: "test".into() });
        let id = hub.open_stream(KeeperHttpOpen::new(&request, None));
        let stream = Arc::downgrade(&hub.streams.lock().unwrap()[&id]);

        let started = tokio::time::Instant::now();
        let mut frames = hub.attach_stream(&id, 0).unwrap();
        while frames.recv().await.is_some() {}
        while stream.strong_count() > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(started.elapsed() < FINISHED_STREAM_TTL / 2, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_request_that_must_stay_with_its_host_does_not_follow_a_redirect() {
        for follow_redirects in [true, false] {
            let (elsewhere, moved_requests) = answering_server("400 Bad Request".into()).await;
            let (url, _) = answering_server(format!("307 Temporary Redirect\r\nlocation: {elsewhere}")).await;
            let request = KeeperModelRequest {
                follow_redirects,
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url, headers: vec![], body: json!({"input": "private"}) },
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

    #[tokio::test]
    async fn mid_stream_fence_replays_straddling_sse_chunk_without_loss_or_duplication() {
        let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, ProviderError>>(16);
        let chunk_rx = Arc::new(Mutex::new(Some(chunk_rx)));
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                let rx = chunk_rx.lock().unwrap().take().expect("single post");
                Box::pin(async move {
                    let body: ByteChunkStream = Box::pin(ChannelBytes(rx));
                    Ok(HttpSseResponse { status: 200, stream: body })
                })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let tracker = Arc::new(NativeStreamTracker::new());
        let ctx = NativeStreamContext {
            session_id: "ses_1".into(),
            run_id: "run_1".into(),
            client: hub.clone(),
            tracker: tracker.clone(),
            agy_gen_id: None,
        };
        let mut old_stream = open_keeper_model_stream(
            ctx.clone(),
            KeeperModelRequest {
                timeouts: idle_after(30),
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "http://example.invalid/stream".into(), headers: vec![], body: json!({}) },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Send first complete SSE event + HALF of a second SSE event before fencing!
        let part1 = br#"data: {"candidates":[{"content":{"parts":[{"text":"Hello "}]}}]}

data: {"candidates":[{"content":{"parts":[{"text":"wor"#;
        chunk_tx.send(Ok(Bytes::from_static(part1))).await.unwrap();

        let mut collected_text = String::new();
        match next_ev(&mut old_stream).await.unwrap().unwrap() {
            ModelEvent::TextDelta { text } => collected_text.push_str(&text),
            other => panic!("expected TextDelta, got {other:?}"),
        }
        assert_eq!(collected_text, "Hello ");

        // Fence while second SSE event is half-transmitted!
        assert!(tracker.fence_session("ses_1", 42).await.unwrap());
        let handoff: NativeStreamHandoff = match next_ev(&mut old_stream).await.unwrap().unwrap() {
            ModelEvent::NativeItemCaptured { item } => {
                assert_eq!(item.backend, NATIVE_KEEPER_BACKEND);
                assert_eq!(item.kind, KEEPER_FENCE_KIND);
                assert_eq!(item.payload["deploy_id"], 42);
                serde_json::from_value(item.payload["native"].clone()).unwrap()
            }
            other => panic!("expected fence event, got {other:?}"),
        };
        assert!(handoff.head_received);
        assert!(handoff.retry_spec.is_some(), "without output the answer can still start over, within the same budget");
        assert_eq!(handoff.cut_offset, part1.len() as u64);

        // Upstream keeps streaming during brain switch!
        let part2 = br#"ld!"}],"role":"model"},"finishReason":"STOP"}]}

"#;
        chunk_tx.send(Ok(Bytes::from_static(part2))).await.unwrap();
        drop(chunk_tx);

        // Preserve and drop old stream (simulates old brain detach).
        assert!(tracker.preserve_session("ses_1"));
        drop(old_stream);

        // New brain resumes from handoff with a fresh tracker & decoder!
        let new_tracker = Arc::new(NativeStreamTracker::new());
        let new_ctx = NativeStreamContext {
            session_id: "ses_1".into(),
            run_id: "run_1".into(),
            client: hub.clone(),
            tracker: new_tracker,
            agy_gen_id: None,
        };
        let mut new_stream =
            resume_keeper_model_stream(new_ctx, handoff, None, CancellationToken::new()).await.unwrap();

        let mut saw_finished = false;
        while let Some(item) = next_ev(&mut new_stream).await {
            match item.unwrap() {
                ModelEvent::TextDelta { text } => collected_text.push_str(&text),
                ModelEvent::Finished { finish_reason, .. } => {
                    assert_eq!(finish_reason, "stop");
                    saw_finished = true;
                }
                _ => {}
            }
        }
        assert_eq!(collected_text, "Hello world!");
        assert!(saw_finished);
    }

    #[tokio::test]
    async fn fence_while_awaiting_headers_survives_handoff_and_delivers_on_new_brain() {
        let (head_tx, head_rx) = oneshot::channel::<()>();
        let head_rx = Arc::new(Mutex::new(Some(head_rx)));
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                let rx = head_rx.lock().unwrap().take().expect("single post");
                Box::pin(async move {
                    let _ = rx.await;
                    let (tx, body_rx) = mpsc::channel(4);
                    tx.send(Ok(Bytes::from_static(
                        br#"data: {"candidates":[{"content":{"parts":[{"text":"after-ttft"}]},"finishReason":"STOP"}]}

"#,
                    )))
                    .await
                    .unwrap();
                    drop(tx);
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(body_rx)) })
                })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let tracker = Arc::new(NativeStreamTracker::new());
        let mut old_stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_ttft".into(),
                run_id: "run_ttft".into(),
                client: hub.clone(),
                tracker: tracker.clone(),
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(30),
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "http://example.invalid/stream".into(), headers: vec![], body: json!({}) },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Fence BEFORE response headers arrive!
        assert!(tracker.fence_session("ses_ttft", 77).await.unwrap());
        let handoff: NativeStreamHandoff = match next_ev(&mut old_stream).await.unwrap().unwrap() {
            ModelEvent::NativeItemCaptured { item } => serde_json::from_value(item.payload["native"].clone()).unwrap(),
            other => panic!("expected fence event, got {other:?}"),
        };
        assert!(!handoff.head_received);
        assert_eq!(handoff.cut_offset, 0);

        assert!(tracker.preserve_session("ses_ttft"));
        drop(old_stream);

        let mut new_stream = resume_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_ttft".into(),
                run_id: "run_ttft".into(),
                client: hub.clone(),
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            },
            handoff,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Now upstream finally sends headers & body while new brain is attached!
        let _ = head_tx.send(());

        let mut text = String::new();
        while let Some(item) = next_ev(&mut new_stream).await {
            if let ModelEvent::TextDelta { text: t } = item.unwrap() {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "after-ttft");
    }

    #[tokio::test]
    async fn fence_abort_resumes_old_stream_without_dropping_bytes() {
        let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, ProviderError>>(8);
        let chunk_rx = Arc::new(Mutex::new(Some(chunk_rx)));
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                let rx = chunk_rx.lock().unwrap().take().expect("single post");
                Box::pin(async move { Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) }) })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let tracker = Arc::new(NativeStreamTracker::new());
        let mut stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_abort".into(),
                run_id: "run_abort".into(),
                client: hub.clone(),
                tracker: tracker.clone(),
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(30),
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "http://example.invalid/stream".into(), headers: vec![], body: json!({}) },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        chunk_tx
            .send(Ok(Bytes::from_static(
                br#"data: {"candidates":[{"content":{"parts":[{"text":"A"}]}}]}

"#,
            )))
            .await
            .unwrap();
        let mut text = String::new();
        if let ModelEvent::TextDelta { text: t } = next_ev(&mut stream).await.unwrap().unwrap() {
            text.push_str(&t);
        }

        assert!(tracker.fence_session("ses_abort", 99).await.unwrap());
        let _fence = next_ev(&mut stream).await.unwrap().unwrap();

        // Chunks arrive while fenced, then deploy aborts and resumes!
        chunk_tx
            .send(Ok(Bytes::from_static(
                br#"data: {"candidates":[{"content":{"parts":[{"text":"B"}]},"finishReason":"STOP"}]}

"#,
            )))
            .await
            .unwrap();
        drop(chunk_tx);
        tracker.resume_all(99).await;

        while let Some(item) = next_ev(&mut stream).await {
            if let ModelEvent::TextDelta { text: t } = item.unwrap() {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "AB");
    }

    #[tokio::test]
    async fn head_error_retry_reopens_stream_after_terminal_delivery() {
        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_cb = Arc::clone(&attempts);
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                let n = attempts_cb.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 {
                        return Err(HttpTransportError::Status(HttpStatusFailure {
                            status: 502,
                            retry_after_ms: None,
                            body: r#"{"error":{"code":502,"message":"upstream HTTP 502: EOF","status":"UNAVAILABLE"}}"#
                                .into(),
                        }));
                    }
                    if n == 1 {
                        return Err(HttpTransportError::Status(HttpStatusFailure {
                            status: 502,
                            retry_after_ms: None,
                            body: r#"{"error":{"code":502,"message":"upstream HTTP 502: net/http: timeout awaiting response headers","status":"UNAVAILABLE"}}"#.into(),
                        }));
                    }
                    let (tx, rx) = mpsc::channel(4);
                    tx.send(Ok(Bytes::from_static(
                        br#"data: {"candidates":[{"content":{"parts":[{"text":"recovered!"}]},"finishReason":"STOP"}]}

"#,
                    )))
                    .await
                    .unwrap();
                    drop(tx);
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
                })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let tracker = Arc::new(NativeStreamTracker::new());
        let notices = Arc::new(Mutex::new(Vec::<RetryNotice>::new()));
        let notices_cb = Arc::clone(&notices);
        let mut stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_reopen".into(),
                run_id: "run_reopen".into(),
                client: hub.clone(),
                tracker,
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(330),
                retry_policy: RetryPolicy {
                    max_retries: 5,
                    initial_backoff_ms: 5,
                    max_backoff_ms: 10,
                    ..RetryPolicy::default()
                },
                retry_observer: Some(Arc::new(move |n| notices_cb.lock().unwrap().push(n))),
                ..KeeperModelRequest::new(
                    HttpRequestSpec {
                        url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse".into(),
                        headers: vec![],
                        body: json!({}),
                    },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let mut text = String::new();
        while let Some(item) = next_ev(&mut stream).await {
            if let ModelEvent::TextDelta { text: t } = item.unwrap() {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "recovered!");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(notices.lock().unwrap().len(), 2);
        drop(stream);
        tokio::task::yield_now().await;
        assert_eq!(hub.active_count(), 0);
    }

    #[tokio::test]
    async fn pre_output_mid_stream_error_and_premature_eof_retry_transparently() {
        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_cb = Arc::clone(&attempts);
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                let n = attempts_cb.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let (tx, rx) = mpsc::channel(4);
                    match n {
                        0 => {
                            // 200 OK followed by empty premature EOF (0 events emitted)
                            drop(tx);
                        }
                        1 => {
                            // 200 OK followed by in-stream UPSTREAM_STREAM_ERROR JSON event
                            tx.send(Ok(Bytes::from_static(
                                br#"data: {"error":{"code":502,"message":"Could not read Gemini response: unexpected EOF","status":"UNAVAILABLE","details":[{"reason":"UPSTREAM_STREAM_ERROR"}]}}

"#,
                            )))
                            .await
                            .unwrap();
                            drop(tx);
                        }
                        _ => {
                            tx.send(Ok(Bytes::from_static(
                                br#"data: {"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]}

"#,
                            )))
                            .await
                            .unwrap();
                            drop(tx);
                        }
                    }
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
                })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let mut stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_pre_out".into(),
                run_id: "run_pre_out".into(),
                client: hub,
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(30),
                retry_policy: RetryPolicy {
                    max_retries: 4,
                    initial_backoff_ms: 5,
                    max_backoff_ms: 10,
                    ..RetryPolicy::default()
                },
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "http://127.0.0.1:8790/stream".into(), headers: vec![], body: json!({}) },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let mut text = String::new();
        while let Some(item) = next_ev(&mut stream).await {
            if let ModelEvent::TextDelta { text: t } = item.unwrap() {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "hello");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn post_output_mid_stream_error_does_not_retry() {
        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_cb = Arc::clone(&attempts);
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                attempts_cb.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let (tx, rx) = mpsc::channel(4);
                    tx.send(Ok(Bytes::from_static(
                        br#"data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}

"#,
                    )))
                    .await
                    .unwrap();
                    tx.send(Err(ProviderError::Transport {
                        message: "socket reset mid-stream".into(),
                        retryable: true,
                    }))
                    .await
                    .unwrap();
                    drop(tx);
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
                })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let mut stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_post_out".into(),
                run_id: "run_post_out".into(),
                client: hub,
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(30),
                retry_policy: RetryPolicy {
                    max_retries: 4,
                    initial_backoff_ms: 5,
                    max_backoff_ms: 10,
                    ..RetryPolicy::default()
                },
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "http://127.0.0.1:8790/stream".into(), headers: vec![], body: json!({}) },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        match next_ev(&mut stream).await.unwrap().unwrap() {
            ModelEvent::TextDelta { text } => assert_eq!(text, "partial"),
            other => panic!("expected partial text, got {other:?}"),
        }
        let err = next_ev(&mut stream).await.unwrap().unwrap_err();
        assert!(matches!(err, ProviderError::Transport { retryable: true, .. }), "{err:?}");
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "must not silently retry after emitting output");
    }

    /// 第 n 次请求依次发出第 n 组分块，超出时重复最后一组。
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

    async fn collect_with_retries(
        transport: Arc<dyn HttpTransport>,
        decoder: NativeDecoderSpec,
        max_retries: u32,
    ) -> (Vec<Result<ModelEvent, ProviderError>>, Vec<RetryNotice>) {
        let notices = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&notices);
        let mut stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_overload".into(),
                run_id: "run_overload".into(),
                client: Arc::new(HttpStreamHub::with_transport(transport)),
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(30),
                retry_policy: RetryPolicy {
                    max_retries,
                    initial_backoff_ms: 5,
                    max_backoff_ms: 10,
                    ..RetryPolicy::default()
                },
                retry_observer: Some(Arc::new(move |notice| seen.lock().unwrap().push(notice))),
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "https://upstream.test/v1".into(), headers: vec![], body: json!({}) },
                    decoder,
                )
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Some(event) = next_ev(&mut stream).await {
            events.push(event);
        }
        let notices = notices.lock().unwrap().clone();
        (events, notices)
    }

    fn sse(event: Value) -> String {
        format!("data: {event}\n\n")
    }

    fn text_of(events: &[Result<ModelEvent, ProviderError>]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                Ok(ModelEvent::TextDelta { text }) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// (解码器, 先到的元数据, 正文, 过载, 正常结束) / (decoder, leading metadata, text, overload, normal end)
    fn overload_scripts() -> Vec<(NativeDecoderSpec, String, String, String, String)> {
        vec![
            (
                NativeDecoderSpec::Anthropic { quota_bucket_id: "anthropic:test".into() },
                sse(json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 7}}})),
                sse(
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "hello"}}),
                ),
                sse(json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}})),
                sse(json!({"type": "content_block_stop", "index": 0}))
                    + &sse(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}))
                    + &sse(json!({"type": "message_stop"})),
            ),
            (
                NativeDecoderSpec::Responses { quota_bucket_id: "openai:test".into(), read_openai_cache_writes: false },
                sse(json!({"type": "response.created", "response": {"id": "r", "service_tier": "default"}})),
                sse(json!({"type": "response.output_text.delta", "delta": "hello"})),
                sse(
                    json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "busy"}}}),
                ),
                sse(json!({"type": "response.completed", "response": {"id": "r", "status": "completed"}})),
            ),
            (
                NativeDecoderSpec::ChatCompletions { quota_bucket_id: "chat:test".into() },
                sse(json!({"choices": [], "usage": {"prompt_tokens": 7}})),
                sse(json!({"choices": [{"index": 0, "delta": {"content": "hello"}}]})),
                sse(json!({"error": {"code": 503, "message": "busy"}})),
                sse(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})) + "data: [DONE]\n\n",
            ),
        ]
    }

    #[tokio::test]
    async fn in_stream_overload_before_output_is_retried() {
        for (decoder, metadata, text, overload, end) in overload_scripts() {
            let (attempts, transport) =
                scripted_bodies(vec![vec![metadata.clone(), overload], vec![metadata, text, end]]);
            let (events, notices) = collect_with_retries(transport, decoder, 4).await;
            assert!(events.iter().all(Result::is_ok), "{events:?}");
            assert_eq!(text_of(&events), "hello");
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            assert_eq!(notices.len(), 1);
        }
    }

    #[tokio::test]
    async fn in_stream_overload_after_output_is_not_replayed() {
        for (decoder, metadata, text, overload, _) in overload_scripts() {
            // 正文和过载可能分两批到，也可能同一批到 / Text and overload arrive in separate chunks or in the same one.
            for body in
                [vec![metadata.clone(), text.clone(), overload.clone()], vec![format!("{metadata}{text}{overload}")]]
            {
                let (attempts, transport) = scripted_bodies(vec![body]);
                let (events, notices) = collect_with_retries(transport, decoder.clone(), 4).await;
                assert_eq!(text_of(&events), "hello");
                assert!(
                    matches!(events.last(), Some(Err(ProviderError::Transport { message, retryable: true })) if message.contains("busy")),
                    "the turn retries after it dropped the partial output: {events:?}"
                );
                assert_eq!(attempts.load(Ordering::SeqCst), 1);
                assert!(notices.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_success_status_without_any_sse_event_is_retried_and_then_reported() {
        let decoders = overload_scripts()
            .into_iter()
            .map(|script| script.0)
            .chain([NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() }]);
        for decoder in decoders {
            for body in ["", "<html>login to the hotel network</html>", "{\"error\":\"bad gateway\"}\n"] {
                let (attempts, transport) = scripted_bodies(vec![vec![body.to_owned(), String::new()]]);
                let (events, notices) = collect_with_retries(transport, decoder.clone(), 2).await;
                let [Err(ProviderError::Transport { message, retryable: true })] = events.as_slice() else {
                    panic!("{events:?}")
                };
                assert!(message.contains(body.trim()), "{message}");
                assert_eq!(attempts.load(Ordering::SeqCst), 3);
                assert_eq!(notices.len(), 2);
            }
        }
    }

    #[tokio::test]
    async fn repeated_in_stream_overload_stops_at_the_retry_limit() {
        for (decoder, metadata, _, overload, _) in overload_scripts() {
            let (attempts, transport) = scripted_bodies(vec![vec![metadata, overload]]);
            let (events, notices) = collect_with_retries(transport, decoder, 2).await;
            assert!(
                matches!(events.last(), Some(Err(ProviderError::Transport { message, retryable: true })) if message.contains("busy") && message.ends_with("(gave up after 2 retries)")),
                "{events:?}"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 3);
            assert_eq!(notices.iter().map(|n| n.attempt).collect::<Vec<_>>(), [1, 2]);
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
                KeeperModelRequest {
                    timeouts: idle_after(30),
                    ..KeeperModelRequest::new(
                        HttpRequestSpec { url: "https://upstream.test/v1".into(), headers: vec![], body: json!({}) },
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

    #[tokio::test(start_paused = true)]
    async fn an_idle_stall_is_reported_and_not_replayed() {
        let attempts = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&attempts);
        let transport = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                seen.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    let (silent, rx) = mpsc::channel(1);
                    tokio::spawn(async move { silent.closed().await });
                    Ok(HttpSseResponse { status: 200, stream: Box::pin(ChannelBytes(rx)) })
                })
            }),
        });
        let decoder = NativeDecoderSpec::Anthropic { quota_bucket_id: "test".into() };
        let (events, notices) = collect_with_retries(transport, decoder, 4).await;
        assert!(
            matches!(&events[..], [Err(ProviderError::Transport { message, retryable: true })] if message.contains("idle timeout")),
            "{events:?}"
        );
        assert_eq!((attempts.load(Ordering::SeqCst), notices.len()), (1, 0));
    }

    #[tokio::test]
    async fn cancellation_wakes_during_retry_backoff_immediately() {
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                Box::pin(async move {
                    Err(HttpTransportError::Status(HttpStatusFailure {
                        status: 502,
                        retry_after_ms: None,
                        body: r#"{"error":{"code":502,"message":"EOF","status":"UNAVAILABLE"}}"#.into(),
                    }))
                })
            }),
        });

        let hub = Arc::new(HttpStreamHub::with_transport(transport));
        let cancel = CancellationToken::new();
        let mut stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_cancel".into(),
                run_id: "run_cancel".into(),
                client: hub,
                tracker: Arc::new(NativeStreamTracker::new()),
                agy_gen_id: None,
            },
            KeeperModelRequest {
                timeouts: idle_after(30),
                retry_policy: RetryPolicy {
                    max_retries: 3,
                    initial_backoff_ms: 30_000,
                    max_backoff_ms: 30_000,
                    ..RetryPolicy::default()
                },
                ..KeeperModelRequest::new(
                    HttpRequestSpec { url: "http://127.0.0.1:8790/stream".into(), headers: vec![], body: json!({}) },
                    NativeDecoderSpec::GeminiNative { quota_bucket_id: "agy:test".into() },
                )
            },
            cancel.clone(),
        )
        .await
        .unwrap();

        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_bg.cancel();
        });

        let res = tokio::time::timeout(Duration::from_secs(10), next_ev(&mut stream))
            .await
            .expect("cancellation must wake the 30 s backoff promptly");
        assert!(matches!(res, Some(Err(ProviderError::Cancelled))), "{res:?}");
    }
}
