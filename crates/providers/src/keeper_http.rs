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
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::anthropic::AnthropicStreamDecoder;
use crate::chat_completions::ChatCompletionsStreamDecoder;
use crate::gemini_native::GeminiNativeStreamDecoder;
use crate::responses::ResponsesStreamDecoder;
use crate::stream::{
    classify_http_failure, commits_output, compact_retry_reason, notify_retry, HttpRequestSpec,
    HttpStatusFailure, HttpTimeoutConfig, HttpTransport, HttpTransportError, ReqwestTransport,
    RetryNotice, RetryObserver, RetryPolicy, RetrySignal, SseEventDecoder, SseParser,
    DEFAULT_ERROR_BODY_TIMEOUT, DEFAULT_RESPONSE_HEADER_TIMEOUT,
};
use crate::{BoxFuture, ModelStream};

/// Maximum raw SSE bytes retained in memory for deterministic mid-stream handoff replay (32 MiB).
pub const MAX_REPLAY_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const ATTACH_CHANNEL_CAPACITY: usize = 32;
/// Retain lightweight open request specs briefly after terminal frame delivery so brain-side
/// backoff retries can always call `http_reopen` without racing against active-stream eviction.
const REOPEN_SPEC_TTL: Duration = Duration::from_secs(300);
const MAX_REOPEN_SPECS: usize = 512;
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
}

impl KeeperHttpOpen {
    pub fn from_spec(
        spec: &HttpRequestSpec,
        timeouts: HttpTimeoutConfig,
        idle_timeout: Duration,
        agy_gen_id: Option<String>,
    ) -> Self {
        Self {
            url: spec.url.clone(),
            headers: spec.headers.clone(),
            body: spec.body.clone(),
            connect_timeout_ms: timeouts.connect_timeout.as_millis().min(u64::MAX as u128) as u64,
            header_timeout_ms: DEFAULT_RESPONSE_HEADER_TIMEOUT
                .as_millis()
                .min(u64::MAX as u128) as u64,
            idle_timeout_ms: idle_timeout.as_millis().min(u64::MAX as u128) as u64,
            agy_gen_id,
        }
    }

    pub fn to_spec(&self) -> HttpRequestSpec {
        HttpRequestSpec {
            url: self.url.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
        }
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

    fn into_retry_parts(self, is_gemini: bool) -> (ProviderError, bool, Option<u64>, bool) {
        match self {
            Self::Error {
                status: Some(status),
                retry_after_ms,
                body,
                ..
            } => {
                let failure = HttpStatusFailure {
                    status,
                    body: body.unwrap_or_default(),
                    retry_after_ms,
                };
                let lower_body = failure.body.to_ascii_lowercase();
                let is_agy_header_timeout = matches!(status, 502 | 504)
                    && (lower_body.contains("timeout awaiting response headers")
                        || lower_body.contains("agy_timeout")
                        || lower_body.contains("timed out waiting for gemini"));
                let (mapped, retryable, after) = if is_gemini {
                    crate::gemini_native::classify_gemini_http_failure(failure)
                } else {
                    HttpTransportError::Status(failure).into_retry_parts()
                };
                (mapped, retryable, after, is_agy_header_timeout)
            }
            Self::Error {
                message, retryable, ..
            } => {
                if message == "cancelled" {
                    return (ProviderError::Cancelled, false, None, false);
                }
                let is_header_timeout = message.starts_with("no response headers after ");
                if message == "Upstream echoed a credential; response suppressed" {
                    return (ProviderError::Protocol { message }, false, None, false);
                }
                (
                    ProviderError::Transport { message, retryable },
                    retryable,
                    None,
                    is_header_timeout,
                )
            }
            _ => (
                ProviderError::Protocol {
                    message: "unexpected keeper http frame".to_owned(),
                },
                false,
                None,
                false,
            ),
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
    pub(crate) fn build(&self, signal: RetrySignal) -> Box<dyn SseEventDecoder> {
        match self {
            Self::GeminiNative { quota_bucket_id } => {
                Box::new(GeminiNativeStreamDecoder::new(QuotaBucketId::new(
                    quota_bucket_id.clone(),
                )))
            }
            Self::Anthropic { quota_bucket_id } => {
                let mut d =
                    AnthropicStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone()));
                d.retry_signal = signal;
                Box::new(d)
            }
            Self::Responses {
                quota_bucket_id,
                read_openai_cache_writes,
            } => {
                let mut d =
                    ResponsesStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone()));
                d.retry_signal = signal;
                d.read_openai_cache_writes = *read_openai_cache_writes;
                Box::new(d)
            }
            Self::ChatCompletions { quota_bucket_id } => Box::new(
                ChatCompletionsStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())),
            ),
        }
    }

    pub fn is_gemini(&self) -> bool {
        matches!(self, Self::GeminiNative { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NativeRetrySpec {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    #[serde(default = "default_multiplier")]
    pub multiplier: f64,
    pub attempt: u32,
    pub header_timeout_elapsed_ms: u64,
    pub max_header_timeout_retry_total_ms: u64,
}

fn default_multiplier() -> f64 {
    2.0
}

impl NativeRetrySpec {
    pub fn from_policy(policy: &RetryPolicy, max_header_timeout_retry_total: Duration) -> Self {
        Self {
            max_retries: policy.max_retries,
            initial_backoff_ms: policy.initial_backoff_ms,
            max_backoff_ms: policy.max_backoff_ms,
            multiplier: policy.multiplier,
            attempt: 0,
            header_timeout_elapsed_ms: 0,
            max_header_timeout_retry_total_ms: max_header_timeout_retry_total
                .as_millis()
                .min(u64::MAX as u128) as u64,
        }
    }

    pub fn policy(&self) -> RetryPolicy {
        RetryPolicy {
            max_retries: self.max_retries,
            initial_backoff_ms: self.initial_backoff_ms,
            max_backoff_ms: self.max_backoff_ms,
            multiplier: self.multiplier,
        }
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
    pub retry_spec: Option<NativeRetrySpec>,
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
        self.active.lock().unwrap().insert(
            session_id,
            TrackedNativeStream {
                run_id,
                stream_id,
                preserved,
                client,
            },
        );
    }

    pub fn unregister(&self, session_id: &str, stream_id_slot: &Arc<Mutex<String>>) {
        let mut map = self.active.lock().unwrap();
        if map
            .get(session_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.stream_id, stream_id_slot))
        {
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
                Some((
                    session_id.clone(),
                    entry.run_id.clone(),
                    stream_id,
                    Arc::clone(&entry.client),
                ))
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

pub async fn with_native_stream_context<F: std::future::Future>(
    ctx: NativeStreamContext,
    fut: F,
) -> F::Output {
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
    Ready {
        status: u16,
        headers: Vec<(String, String)>,
    },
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
    finished_and_drained: bool,
}

struct ManagedHttpStream {
    open_req: KeeperHttpOpen,
    state: Mutex<StreamBufferState>,
    notify: Notify,
    cancel: CancellationToken,
    agy_gen_id: Option<String>,
    gen_hooks: Option<GenRefHooks>,
    released_gen: AtomicBool,
}

impl ManagedHttpStream {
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
    transport_factory:
        Arc<dyn Fn(&str, HttpTimeoutConfig, Duration) -> Arc<dyn HttpTransport> + Send + Sync>,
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
        if let Some(oldest_key) = specs
            .iter()
            .min_by_key(|(_, (_, exp))| *exp)
            .map(|(k, _)| k.clone())
        {
            specs.remove(&oldest_key);
        }
    }
    specs.insert(stream_id.to_owned(), (open_req, now + REOPEN_SPEC_TTL));
}

impl HttpStreamHub {
    pub fn new(gen_hooks: Option<GenRefHooks>) -> Self {
        let client_pool: Arc<Mutex<HashMap<(u64, bool), reqwest::Client>>> =
            Arc::new(Mutex::new(HashMap::new()));
        Self {
            streams: Arc::new(Mutex::new(HashMap::new())),
            reopen_specs: Arc::new(Mutex::new(HashMap::new())),
            seq: Arc::new(AtomicU64::new(1)),
            transport_factory: Arc::new(move |url, timeouts, header_timeout| {
                let loopback = is_loopback_url(url);
                let connect_ms = timeouts.connect_timeout.as_millis().min(u64::MAX as u128) as u64;
                let client = {
                    let mut pool = client_pool.lock().unwrap();
                    pool.entry((connect_ms, loopback))
                        .or_insert_with(|| {
                            let mut builder = reqwest::Client::builder()
                                .connect_timeout(timeouts.connect_timeout)
                                .pool_max_idle_per_host(if loopback { 16 } else { 8 })
                                .pool_idle_timeout(Duration::from_secs(30))
                                .tcp_keepalive(Some(Duration::from_secs(30)));
                            if loopback {
                                builder = builder.no_proxy();
                            }
                            builder
                                .build()
                                .expect("keeper pooled reqwest client builder should succeed")
                        })
                        .clone()
                };
                Arc::new(
                    ReqwestTransport::with_client(client)
                        .with_response_timeouts(header_timeout, DEFAULT_ERROR_BODY_TIMEOUT),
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
            transport_factory: Arc::new(move |_, _, _| Arc::clone(&transport)),
            gen_hooks: None,
        }
    }

    pub fn active_count(&self) -> usize {
        self.streams.lock().unwrap().len()
    }

    pub fn open_stream(&self, req: KeeperHttpOpen) -> String {
        let id = format!(
            "khttp-{}",
            self.seq.fetch_add(1, Ordering::Relaxed)
        );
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
                finished_and_drained: false,
            }),
            notify: Notify::new(),
            cancel: cancel.clone(),
            released_gen: AtomicBool::new(false),
        });
        self.streams
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::clone(&entry));

        let transport = (self.transport_factory)(&req.url, req.timeouts(), req.header_timeout());
        let idle_timeout = Duration::from_millis(req.idle_timeout_ms.max(1_000));
        let spec = req.to_spec();
        let secrets: Vec<String> = spec.credentials().map(str::to_owned).collect();
        let streams_map = Arc::clone(&self.streams);
        let stream_id = id.clone();

        tokio::spawn(async move {
            let mut secret_scanner = if secrets.is_empty() {
                None
            } else {
                Some((SseParser::new(), secrets))
            };
            match transport.post_sse(spec, cancel.clone()).await {
                Ok(mut resp) => {
                    {
                        let mut st = entry.state.lock().unwrap();
                        st.head = StreamHeadState::Ready {
                            status: resp.status,
                            headers: Vec::new(),
                        };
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
                                        let leaked = events.iter().any(|ev| {
                                            secrets.iter().any(|k| {
                                                ev.data.contains(k)
                                                    || ev.event.as_ref().is_some_and(|s| s.contains(k))
                                                    || ev.id.as_ref().is_some_and(|s| s.contains(k))
                                            })
                                        });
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

            // Retain completed stream briefly for late handoff attach, then reap automatically.
            let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(120);
            loop {
                {
                    let st = entry.state.lock().unwrap();
                    if st.finished_and_drained {
                        break;
                    }
                }
                let now = tokio::time::Instant::now();
                if now >= reap_deadline {
                    break;
                }
                let _ = tokio::time::timeout(reap_deadline - now, entry.notify.notified()).await;
            }
            streams_map.lock().unwrap().remove(&stream_id);
        });

        id
    }

    pub fn reopen_stream(&self, prev_stream_id: &str) -> Result<String, ProviderError> {
        let req = {
            let active_req = self
                .streams
                .lock()
                .unwrap()
                .get(prev_stream_id)
                .map(|prev| prev.open_req.clone());
            if let Some(req) = active_req {
                self.reopen_specs.lock().unwrap().remove(prev_stream_id);
                req
            } else {
                let now = tokio::time::Instant::now();
                let mut specs = self.reopen_specs.lock().unwrap();
                specs.retain(|_, (_, exp)| *exp > now);
                specs
                    .remove(prev_stream_id)
                    .map(|(req, _)| req)
                    .ok_or_else(|| ProviderError::Transport {
                        message: format!(
                            "keeper http stream {prev_stream_id} not found for reopen"
                        ),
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
        let entry = self
            .streams
            .lock()
            .unwrap()
            .get(stream_id)
            .cloned()
            .ok_or_else(|| ProviderError::Transport {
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
                    let mut st = entry.state.lock().unwrap();
                    if st.attachment_gen != my_gen {
                        break;
                    }
                    if !head_sent {
                        match &st.head {
                            StreamHeadState::Ready { status, headers } => {
                                head_sent = true;
                                Some((
                                    KeeperHttpFrame::Head {
                                        status: *status,
                                        headers: headers.clone(),
                                    },
                                    false,
                                ))
                            }
                            StreamHeadState::Failed(err) => {
                                let cloned = err.clone();
                                st.finished_and_drained = true;
                                Some((cloned, true))
                            }
                            StreamHeadState::Pending => {
                                if let Some(deploy_id) = st.fenced_deploy {
                                    if fenced_emitted != Some(deploy_id) {
                                        fenced_emitted = Some(deploy_id);
                                        Some((
                                            KeeperHttpFrame::Fence {
                                                deploy_id,
                                                offset: 0,
                                                head_received: false,
                                            },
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
                            Some((
                                KeeperHttpFrame::Fence {
                                    deploy_id,
                                    offset: cursor,
                                    head_received: true,
                                },
                                false,
                            ))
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
                                found = Some((
                                    KeeperHttpFrame::Chunk {
                                        offset: off,
                                        data_b64: b64,
                                    },
                                    false,
                                ));
                                break;
                            }
                        }
                        if found.is_some() {
                            found
                        } else if st.eof {
                            st.finished_and_drained = true;
                            Some((
                                KeeperHttpFrame::Eof {
                                    total_bytes: st.total_bytes,
                                },
                                true,
                            ))
                        } else if let Some(err) = st.body_error.clone() {
                            st.finished_and_drained = true;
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
            if !st.replayable || st.finished_and_drained {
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
        if let Some(entry) = self.streams.lock().unwrap().remove(stream_id) {
            entry.cancel.cancel();
            {
                let mut st = entry.state.lock().unwrap();
                st.finished_and_drained = true;
            }
            entry.notify.notify_waiters();
            entry.release_gen_once();
        }
    }

    pub fn cancel_all(&self) {
        self.reopen_specs.lock().unwrap().clear();
        let entries: Vec<Arc<ManagedHttpStream>> = self
            .streams
            .lock()
            .unwrap()
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            entry.cancel.cancel();
            {
                let mut st = entry.state.lock().unwrap();
                st.finished_and_drained = true;
            }
            entry.notify.notify_waiters();
            entry.release_gen_once();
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

async fn futures_util_next(
    stream: &mut crate::stream::ByteChunkStream,
) -> Option<Result<Bytes, ProviderError>> {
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
        reopen_prev_id: String,
    },
    Reopening {
        fut: BoxFuture<Result<(String, mpsc::Receiver<KeeperHttpFrame>), ProviderError>>,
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
    retry_spec: NativeRetrySpec,
    retry_observer: Option<RetryObserver>,
    agy_rotator: Option<AgyAccountRotator>,
    sse: SseParser,
    decoder: Box<dyn SseEventDecoder>,
    /// 上游在流内明确拒绝（如过载）时由解码器置位 / Set by the decoder when the upstream refuses inside the stream, such as overload.
    retry_signal: RetrySignal,
    pending_events: VecDeque<ModelEvent>,
    has_emitted_output: bool,
    /// 已交出元数据以外的内容 / Something other than metadata went out.
    committed: bool,
    phase: KeeperStreamPhase,
}

impl Drop for KeeperModelStream {
    fn drop(&mut self) {
        if let Some(reg) = self.registration.take() {
            reg.tracker.unregister(&reg.session_id, &reg.stream_id_slot);
        }
        if !self.preserved.load(Ordering::Acquire) && !self.stream_id.is_empty() {
            let client = Arc::clone(&self.client);
            let sid = self.stream_id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = client.cancel(sid).await;
                });
            }
        }
    }
}

impl KeeperModelStream {
    fn build_fence_event(&self, deploy_id: u64, cut_offset: u64, head_received: bool) -> ModelEvent {
        let handoff = NativeStreamHandoff {
            stream_id: self.stream_id.clone(),
            cut_offset,
            head_received,
            idle_timeout_ms: self.idle_timeout_ms,
            decoder: self.decoder_spec.clone(),
            retry_spec: (!head_received).then(|| self.retry_spec.clone()),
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
        let sse_events = self.sse.push_bytes(bytes)?;
        for ev in sse_events {
            let events = self.decoder.on_sse_event(ev)?;
            if emit {
                self.pending_events.extend(events);
            }
        }
        Ok(())
    }

    /// 连接中断：没交出过事件才重放；上游明确拒绝：没产生过输出才重放。
    /// A broken connection is replayed only before any event went out, an explicit refusal only before any output.
    fn may_replay(&self, err: &ProviderError) -> bool {
        match err {
            ProviderError::Transport { retryable, .. } => *retryable && !self.has_emitted_output,
            ProviderError::Protocol { .. } => {
                self.retry_signal.take()
                    && !self.committed
                    && !self.pending_events.iter().any(commits_output)
            }
            _ => false,
        }
    }

    fn handle_stream_failure(&mut self, err: ProviderError) {
        let outcome = if self.may_replay(&err) {
            self.handle_retryable_failure(err, true, None, false, None)
        } else {
            Err(err)
        };
        if let Err(err) = outcome {
            self.phase = KeeperStreamPhase::Failed { err: Some(err) };
        }
    }

    fn handle_head_error(
        &mut self,
        frame: KeeperHttpFrame,
        attempt_started: tokio::time::Instant,
    ) -> Result<(), ProviderError> {
        let (mapped, retryable, retry_after_ms, is_header_timeout) =
            frame.into_retry_parts(self.decoder_spec.is_gemini());
        self.handle_retryable_failure(
            mapped,
            retryable,
            retry_after_ms,
            is_header_timeout,
            Some(attempt_started),
        )
    }

    fn handle_retryable_failure(
        &mut self,
        mapped: ProviderError,
        mut retryable: bool,
        retry_after_ms: Option<u64>,
        is_header_timeout: bool,
        attempt_started: Option<tokio::time::Instant>,
    ) -> Result<(), ProviderError> {
        if let Some(rotator) = &mut self.agy_rotator {
            match &mapped {
                ProviderError::RateLimited { message, retry_after_ms }
                    if !message.contains("[BUSY]") =>
                {
                    let now = chrono::Utc::now().timestamp_millis();
                    let reset_at_ms = crate::quota_reset::quota_reset_from_message(message, now)
                        .or_else(|| {
                            retry_after_ms
                                .map(|ms| now.saturating_add(ms.min(i64::MAX as u64) as i64))
                        });
                    match rotator
                        .accounts
                        .handle_rate_limit(&rotator.current_key, reset_at_ms, message)
                    {
                        crate::agy_accounts::AgyRotateOutcome::Rotated(next)
                            if rotator.attempted.insert(next.key.clone()) =>
                        {
                            rotator.current_key = next.key;
                            let mut next_open = rotator.base_open.clone();
                            next_open
                                .headers
                                .retain(|(k, _)| !k.eq_ignore_ascii_case("x-harness-agy-account"));
                            next_open
                                .headers
                                .push(("x-harness-agy-account".to_owned(), next.slot));
                            self.retry_spec.attempt = 0;
                            self.retry_spec.header_timeout_elapsed_ms = 0;
                            self.pending_events.clear();
                            let prev = self.stream_id.clone();
                            let client = Arc::clone(&self.client);
                            let fut: BoxFuture<
                                Result<(String, mpsc::Receiver<KeeperHttpFrame>), ProviderError>,
                            > = Box::pin(async move {
                                let new_id = client.open(next_open).await?;
                                let _ = client.cancel(prev).await;
                                let rx = client.attach(new_id.clone(), 0).await?;
                                Ok((new_id, rx))
                            });
                            self.phase = KeeperStreamPhase::Reopening { fut };
                            return Ok(());
                        }
                        crate::agy_accounts::AgyRotateOutcome::Rotated(_) => return Err(mapped),
                        crate::agy_accounts::AgyRotateOutcome::NoAlternate(err) => return Err(err),
                    }
                }
                ProviderError::AuthRequired { message } => {
                    match rotator
                        .accounts
                        .handle_auth_failure(&rotator.current_key, message)
                    {
                        crate::agy_accounts::AgyRotateOutcome::Rotated(next)
                            if rotator.attempted.insert(next.key.clone()) =>
                        {
                            rotator.current_key = next.key;
                            let mut next_open = rotator.base_open.clone();
                            next_open
                                .headers
                                .retain(|(k, _)| !k.eq_ignore_ascii_case("x-harness-agy-account"));
                            next_open
                                .headers
                                .push(("x-harness-agy-account".to_owned(), next.slot));
                            self.retry_spec.attempt = 0;
                            self.retry_spec.header_timeout_elapsed_ms = 0;
                            self.pending_events.clear();
                            let prev = self.stream_id.clone();
                            let client = Arc::clone(&self.client);
                            let fut: BoxFuture<
                                Result<(String, mpsc::Receiver<KeeperHttpFrame>), ProviderError>,
                            > = Box::pin(async move {
                                let new_id = client.open(next_open).await?;
                                let _ = client.cancel(prev).await;
                                let rx = client.attach(new_id.clone(), 0).await?;
                                Ok((new_id, rx))
                            });
                            self.phase = KeeperStreamPhase::Reopening { fut };
                            return Ok(());
                        }
                        crate::agy_accounts::AgyRotateOutcome::Rotated(_) => return Err(mapped),
                        crate::agy_accounts::AgyRotateOutcome::NoAlternate(err) => return Err(err),
                    }
                }
                ProviderError::RateLimited { message, .. } if message.contains("[BUSY]") => {
                    // Never rotate away on local gateway BUSY; allow normal backoff retry.
                }
                _ => {}
            }
            if matches!(mapped, ProviderError::RateLimited { ref message, .. } if !message.contains("[BUSY]"))
            {
                retryable = false;
            }
        }
        if is_header_timeout {
            if let Some(started) = attempt_started {
                let elapsed_ms = started
                    .elapsed()
                    .max(Duration::from_millis(1))
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                self.retry_spec.header_timeout_elapsed_ms = self
                    .retry_spec
                    .header_timeout_elapsed_ms
                    .saturating_add(elapsed_ms);
            }
            if self.retry_spec.header_timeout_elapsed_ms
                >= self.retry_spec.max_header_timeout_retry_total_ms
            {
                return Err(mapped);
            }
        }
        if !retryable || self.retry_spec.attempt >= self.retry_spec.max_retries {
            return Err(mapped);
        }
        let policy = self.retry_spec.policy();
        let delay = policy.delay_for_attempt(self.retry_spec.attempt, retry_after_ms);
        self.retry_spec.attempt += 1;
        let notice = RetryNotice {
            attempt: self.retry_spec.attempt,
            max_retries: self.retry_spec.max_retries,
            delay_ms: delay.as_millis().min(u64::MAX as u128) as u64,
            reason: compact_retry_reason(&mapped),
        };
        if let Some(obs) = &self.retry_observer {
            obs(notice);
        } else {
            notify_retry(notice);
        }
        self.pending_events.clear();
        let prev_id = self.stream_id.clone();
        self.phase = KeeperStreamPhase::SleepingRetry {
            sleep: Box::pin(tokio::time::sleep(delay)),
            reopen_prev_id: prev_id,
        };
        Ok(())
    }
}

impl Stream for KeeperModelStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(ev) = this.pending_events.pop_front() {
                if !is_keeper_fence_event(&ev) {
                    this.has_emitted_output = true;
                    this.committed |= commits_output(&ev);
                }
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
                KeeperStreamPhase::SleepingRetry {
                    sleep,
                    reopen_prev_id,
                } => match sleep.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => {
                        let prev = reopen_prev_id.clone();
                        let client = Arc::clone(&this.client);
                        let fut: BoxFuture<
                            Result<(String, mpsc::Receiver<KeeperHttpFrame>), ProviderError>,
                        > = Box::pin(async move {
                            let new_id = client.reopen(prev.clone()).await?;
                            let _ = client.cancel(prev).await;
                            let rx = client.attach(new_id.clone(), 0).await?;
                            Ok((new_id, rx))
                        });
                        this.phase = KeeperStreamPhase::Reopening { fut };
                    }
                },
                KeeperStreamPhase::Reopening { fut } => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok((new_id, new_rx))) => {
                        this.stream_id = new_id.clone();
                        *this.stream_id_slot.lock().unwrap() = new_id;
                        this.rx = new_rx;
                        this.sse = SseParser::new();
                        this.decoder = this.decoder_spec.build(this.retry_signal.clone());
                        this.phase = KeeperStreamPhase::AwaitingHead {
                            attempt_started: tokio::time::Instant::now(),
                        };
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
                                message: "keeper http attachment closed before response headers"
                                    .to_owned(),
                                retryable: true,
                            };
                            if !this.has_emitted_output {
                                if let Err(final_err) = this.handle_retryable_failure(
                                    err,
                                    true,
                                    None,
                                    false,
                                    Some(started),
                                ) {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(final_err)));
                                }
                            } else {
                                this.phase = KeeperStreamPhase::Done;
                                return Poll::Ready(Some(Err(err)));
                            }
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
                        Poll::Ready(Some(KeeperHttpFrame::Fence {
                            deploy_id,
                            offset,
                            head_received,
                        })) => {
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
                KeeperStreamPhase::Replaying {
                    target_offset,
                    replayed_offset,
                } => {
                    let target = *target_offset;
                    let current = *replayed_offset;
                    if current >= target {
                        this.phase = KeeperStreamPhase::Streaming {
                            consumed_offset: current,
                        };
                        continue;
                    }
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            this.phase = KeeperStreamPhase::Done;
                            return Poll::Ready(Some(Err(ProviderError::Transport {
                                message: "keeper http attachment closed during handoff replay"
                                    .to_owned(),
                                retryable: false,
                            })));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {
                            // Expected first frame from attach(stream_id, 0); head was already validated.
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Chunk { offset, data_b64 })) => {
                            let bytes = match base64::engine::general_purpose::STANDARD
                                .decode(&data_b64)
                            {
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
                                    this.phase = KeeperStreamPhase::Streaming {
                                        consumed_offset: end,
                                    };
                                } else {
                                    this.phase = KeeperStreamPhase::Replaying {
                                        target_offset: target,
                                        replayed_offset: end,
                                    };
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
                                if let Err(err) = this.process_bytes(&bytes[split..], true) {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(err)));
                                }
                                this.phase = KeeperStreamPhase::Streaming {
                                    consumed_offset: end,
                                };
                            }
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence {
                            deploy_id,
                            offset,
                            head_received,
                        })) => {
                            let ev = this.build_fence_event(deploy_id, offset, head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Eof { total_bytes })) => {
                            // Stream reached EOF exactly at cut_offset before we transitioned.
                            let mut tail_events = match this.sse.finish() {
                                Ok(ev) => ev,
                                Err(err) => {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(err)));
                                }
                            };
                            for ev in tail_events.drain(..) {
                                match this.decoder.on_sse_event(ev) {
                                    Ok(events) => this.pending_events.extend(events),
                                    Err(err) => {
                                        this.phase = KeeperStreamPhase::Done;
                                        return Poll::Ready(Some(Err(err)));
                                    }
                                }
                            }
                            match this.decoder.on_eof() {
                                Ok(events) => this.pending_events.extend(events),
                                Err(err) => {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(err)));
                                }
                            }
                            let _ = total_bytes;
                            this.phase = KeeperStreamPhase::Done;
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            let (mapped, _, _, _) = err_frame.into_retry_parts(this.decoder_spec.is_gemini());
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
                            if !this.has_emitted_output {
                                if let Err(final_err) = this.handle_retryable_failure(
                                    err, true, None, false, None,
                                ) {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(final_err)));
                                }
                            } else {
                                this.phase = KeeperStreamPhase::Done;
                                return Poll::Ready(Some(Err(err)));
                            }
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {}
                        Poll::Ready(Some(KeeperHttpFrame::Chunk { offset, data_b64 })) => {
                            let bytes = match base64::engine::general_purpose::STANDARD
                                .decode(&data_b64)
                            {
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
                                this.handle_stream_failure(err);
                                continue;
                            }
                            this.phase = KeeperStreamPhase::Streaming {
                                consumed_offset: end.max(cur_off),
                            };
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence {
                            deploy_id,
                            offset,
                            head_received,
                        })) => {
                            let ev = this.build_fence_event(
                                deploy_id,
                                offset.max(cur_off),
                                head_received,
                            );
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Eof { .. })) => {
                            let mut eof_err: Option<ProviderError> = None;
                            match this.sse.finish() {
                                Ok(tail_events) => {
                                    for ev in tail_events {
                                        match this.decoder.on_sse_event(ev) {
                                            Ok(events) => this.pending_events.extend(events),
                                            Err(err) => {
                                                eof_err = Some(err);
                                                break;
                                            }
                                        }
                                    }
                                    if eof_err.is_none() {
                                        match this.decoder.on_eof() {
                                            Ok(events) => this.pending_events.extend(events),
                                            Err(err) => eof_err = Some(err),
                                        }
                                    }
                                }
                                Err(err) => eof_err = Some(err),
                            }
                            if let Some(err) = eof_err {
                                this.handle_stream_failure(err);
                                continue;
                            }
                            this.phase = KeeperStreamPhase::Done;
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            let (mapped, retryable, retry_after_ms, is_header_timeout) =
                                err_frame.into_retry_parts(this.decoder_spec.is_gemini());
                            if !this.has_emitted_output && retryable {
                                if let Err(final_err) = this.handle_retryable_failure(
                                    mapped,
                                    retryable,
                                    retry_after_ms,
                                    is_header_timeout,
                                    None,
                                ) {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(final_err)));
                                }
                                continue;
                            }
                            this.phase = KeeperStreamPhase::Done;
                            return Poll::Ready(Some(Err(mapped)));
                        }
                    }
                }
            }
        }
    }
}

/// Open a new keeper-hosted native model stream (non-blocking: returns immediately before
/// upstream response headers arrive, so the turn is fenceable even during long TTFT waits).
pub async fn open_keeper_model_stream(
    ctx: NativeStreamContext,
    spec: HttpRequestSpec,
    timeouts: HttpTimeoutConfig,
    idle_timeout: Duration,
    policy: RetryPolicy,
    max_header_timeout_retry_total: Duration,
    decoder_spec: NativeDecoderSpec,
    retry_observer: Option<RetryObserver>,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    open_keeper_model_stream_with_agy_accounts(
        ctx,
        spec,
        timeouts,
        idle_timeout,
        policy,
        max_header_timeout_retry_total,
        decoder_spec,
        None,
        retry_observer,
        cancel,
    )
    .await
}

/// Open a new keeper-hosted native model stream with optional AGY multi-account rotation.
#[allow(clippy::too_many_arguments)]
pub async fn open_keeper_model_stream_with_agy_accounts(
    ctx: NativeStreamContext,
    spec: HttpRequestSpec,
    timeouts: HttpTimeoutConfig,
    idle_timeout: Duration,
    policy: RetryPolicy,
    max_header_timeout_retry_total: Duration,
    decoder_spec: NativeDecoderSpec,
    agy_accounts: Option<Arc<crate::agy_accounts::AgyAccountSession>>,
    retry_observer: Option<RetryObserver>,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    let mut base_open =
        KeeperHttpOpen::from_spec(&spec, timeouts, idle_timeout, ctx.agy_gen_id.clone());
    // For local AGY gateway endpoints, bound response-header wait by the gateway's 330s ladder
    // (Go 300s < Node 315s < Rust 330s) instead of waiting 600s if the sidecar ever stalls.
    if decoder_spec.is_gemini() && is_loopback_url(&spec.url) {
        base_open.header_timeout_ms = idle_timeout.as_millis().min(u64::MAX as u128) as u64;
    }
    let (open, agy_rotator) = if let Some(accounts) = agy_accounts {
        if let Some(account) = accounts.select_account()? {
            let mut open = base_open.clone();
            open.headers
                .retain(|(k, _)| !k.eq_ignore_ascii_case("x-harness-agy-account"));
            open.headers
                .push(("x-harness-agy-account".to_owned(), account.slot.clone()));
            let mut attempted = std::collections::HashSet::new();
            attempted.insert(account.key.clone());
            (
                open,
                Some(AgyAccountRotator {
                    accounts,
                    current_key: account.key,
                    attempted,
                    base_open,
                }),
            )
        } else {
            (base_open, None)
        }
    } else {
        (base_open, None)
    };
    let stream_id = ctx.client.open(open).await?;
    let rx = ctx.client.attach(stream_id.clone(), 0).await?;
    let stream_id_slot = Arc::new(Mutex::new(stream_id.clone()));
    let preserved = Arc::new(AtomicBool::new(false));
    ctx.tracker.register(
        ctx.session_id.clone(),
        ctx.run_id.clone(),
        Arc::clone(&stream_id_slot),
        Arc::clone(&preserved),
        Arc::clone(&ctx.client),
    );
    let retry_signal = RetrySignal::default();
    let decoder = decoder_spec.build(retry_signal.clone());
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
        idle_timeout_ms: idle_timeout.as_millis().min(u64::MAX as u128) as u64,
        decoder_spec,
        retry_spec: NativeRetrySpec::from_policy(&policy, max_header_timeout_retry_total),
        retry_observer,
        agy_rotator,
        sse: SseParser::new(),
        decoder,
        retry_signal,
        pending_events: VecDeque::new(),
        has_emitted_output: false,
        committed: false,
        phase: KeeperStreamPhase::AwaitingHead {
            attempt_started: tokio::time::Instant::now(),
        },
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
    let retry_signal = RetrySignal::default();
    let decoder = handoff.decoder.build(retry_signal.clone());
    let phase = if !handoff.head_received {
        KeeperStreamPhase::AwaitingHead {
            attempt_started: tokio::time::Instant::now(),
        }
    } else if handoff.cut_offset == 0 {
        KeeperStreamPhase::Streaming { consumed_offset: 0 }
    } else {
        KeeperStreamPhase::Replaying {
            target_offset: handoff.cut_offset,
            replayed_offset: 0,
        }
    };
    let default_header_budget = if handoff.decoder.is_gemini() {
        Duration::from_secs(420)
    } else {
        Duration::from_secs(200)
    };
    let retry_spec = handoff.retry_spec.unwrap_or_else(|| {
        NativeRetrySpec::from_policy(&RetryPolicy::default(), default_header_budget)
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
        retry_spec,
        retry_observer,
        agy_rotator: None,
        sse: SseParser::new(),
        decoder,
        retry_signal,
        pending_events: VecDeque::new(),
        has_emitted_output: handoff.head_received && handoff.cut_offset > 0,
        committed: handoff.head_received && handoff.cut_offset > 0,
        phase,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{ByteChunkStream, HttpSseResponse};
    use std::future::poll_fn;

    struct ScriptedTransport {
        on_post: Arc<
            dyn Fn(
                    HttpRequestSpec,
                    CancellationToken,
                ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>>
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

    #[tokio::test]
    async fn mid_stream_fence_replays_straddling_sse_chunk_without_loss_or_duplication() {
        let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, ProviderError>>(16);
        let chunk_rx = Arc::new(Mutex::new(Some(chunk_rx)));
        let transport: Arc<dyn HttpTransport> = Arc::new(ScriptedTransport {
            on_post: Arc::new(move |_req, _cancel| {
                let rx = chunk_rx.lock().unwrap().take().expect("single post");
                Box::pin(async move {
                    let body: ByteChunkStream = Box::pin(ChannelBytes(rx));
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: body,
                    })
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
            HttpRequestSpec {
                url: "http://example.invalid/stream".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy::default(),
            Duration::from_secs(200),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            None,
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
        let mut new_stream = resume_keeper_model_stream(
            new_ctx,
            handoff,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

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
        let (head_tx, head_rx) = tokio::sync::oneshot::channel::<()>();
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
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(ChannelBytes(body_rx)),
                    })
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
            HttpRequestSpec {
                url: "http://example.invalid/stream".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy::default(),
            Duration::from_secs(200),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Fence BEFORE response headers arrive!
        assert!(tracker.fence_session("ses_ttft", 77).await.unwrap());
        let handoff: NativeStreamHandoff = match next_ev(&mut old_stream).await.unwrap().unwrap() {
            ModelEvent::NativeItemCaptured { item } => {
                serde_json::from_value(item.payload["native"].clone()).unwrap()
            }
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
                Box::pin(async move {
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(ChannelBytes(rx)),
                    })
                })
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
            HttpRequestSpec {
                url: "http://example.invalid/stream".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy::default(),
            Duration::from_secs(200),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            None,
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
                            body: r#"{"error":{"code":502,"message":"upstream HTTP 502: EOF","status":"UNAVAILABLE"}}"#.into(),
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
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(ChannelBytes(rx)),
                    })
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
            HttpRequestSpec {
                url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(330),
            RetryPolicy {
                max_retries: 5,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            Duration::from_secs(420),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            Some(Arc::new(move |n| notices_cb.lock().unwrap().push(n))),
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
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(ChannelBytes(rx)),
                    })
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
            HttpRequestSpec {
                url: "http://127.0.0.1:8790/stream".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy {
                max_retries: 4,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            Duration::from_secs(420),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            None,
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
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(ChannelBytes(rx)),
                    })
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
            HttpRequestSpec {
                url: "http://127.0.0.1:8790/stream".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy {
                max_retries: 4,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            Duration::from_secs(420),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            None,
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
                    Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(ChannelBytes(rx)),
                    })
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
            HttpRequestSpec {
                url: "https://upstream.test/v1".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy {
                max_retries,
                initial_backoff_ms: 5,
                max_backoff_ms: 10,
                ..RetryPolicy::default()
            },
            Duration::from_secs(420),
            decoder,
            Some(Arc::new(move |notice| seen.lock().unwrap().push(notice))),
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
                NativeDecoderSpec::Anthropic {
                    quota_bucket_id: "anthropic:test".into(),
                },
                sse(
                    json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 7}}}),
                ),
                sse(
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "hello"}}),
                ),
                sse(
                    json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
                ),
                sse(json!({"type": "content_block_stop", "index": 0}))
                    + &sse(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}))
                    + &sse(json!({"type": "message_stop"})),
            ),
            (
                NativeDecoderSpec::Responses {
                    quota_bucket_id: "openai:test".into(),
                    read_openai_cache_writes: false,
                },
                sse(
                    json!({"type": "response.created", "response": {"id": "r", "service_tier": "default"}}),
                ),
                sse(json!({"type": "response.output_text.delta", "delta": "hello"})),
                sse(
                    json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "busy"}}}),
                ),
                sse(
                    json!({"type": "response.completed", "response": {"id": "r", "status": "completed"}}),
                ),
            ),
        ]
    }

    #[tokio::test]
    async fn in_stream_overload_before_output_is_retried() {
        for (decoder, metadata, text, overload, end) in overload_scripts() {
            let (attempts, transport) = scripted_bodies(vec![
                vec![metadata.clone(), overload],
                vec![metadata, text, end],
            ]);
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
            for body in [
                vec![metadata.clone(), text.clone(), overload.clone()],
                vec![format!("{metadata}{text}{overload}")],
            ] {
                let (attempts, transport) = scripted_bodies(vec![body]);
                let (events, notices) = collect_with_retries(transport, decoder.clone(), 4).await;
                assert_eq!(text_of(&events), "hello");
                assert!(
                    matches!(events.last(), Some(Err(ProviderError::Protocol { message })) if message.contains("busy")),
                    "{events:?}"
                );
                assert_eq!(attempts.load(Ordering::SeqCst), 1);
                assert!(notices.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn repeated_in_stream_overload_stops_at_the_retry_limit() {
        for (decoder, metadata, _, overload, _) in overload_scripts() {
            let (attempts, transport) = scripted_bodies(vec![vec![metadata, overload]]);
            let (events, notices) = collect_with_retries(transport, decoder, 2).await;
            assert!(
                matches!(events.last(), Some(Err(ProviderError::Protocol { message })) if message.contains("busy")),
                "{events:?}"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 3);
            assert_eq!(
                notices.iter().map(|n| n.attempt).collect::<Vec<_>>(),
                [1, 2]
            );
        }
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
            HttpRequestSpec {
                url: "http://127.0.0.1:8790/stream".into(),
                headers: vec![],
                body: json!({}),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy {
                max_retries: 3,
                initial_backoff_ms: 30_000,
                max_backoff_ms: 30_000,
                ..RetryPolicy::default()
            },
            Duration::from_secs(420),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "agy:test".into(),
            },
            None,
            cancel.clone(),
        )
        .await
        .unwrap();

        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_bg.cancel();
        });

        let started = tokio::time::Instant::now();
        let res = tokio::time::timeout(Duration::from_secs(2), next_ev(&mut stream))
            .await
            .expect("cancellation must wake backoff sleep promptly");
        assert!(matches!(res, Some(Err(ProviderError::Cancelled))), "{res:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
