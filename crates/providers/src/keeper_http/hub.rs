//! The keeper side: holds the upstream answers and replays them to whoever reads.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use harness_types::ProviderError;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use super::protocol::{KeeperHttpClient, KeeperHttpFrame, KeeperHttpOpen};
use crate::stream::{
    event_contains, ClientOptions, HttpTransport, ReqwestTransport, SseParser, DEFAULT_ERROR_BODY_TIMEOUT,
};
use crate::BoxFuture;

/// Maximum raw SSE bytes retained in memory for deterministic mid-stream handoff replay (32 MiB).
pub const MAX_REPLAY_BUFFER_BYTES: usize = 32 * 1024 * 1024;

const ATTACH_CHANNEL_CAPACITY: usize = 32;

/// Retain lightweight open request specs briefly after terminal frame delivery so brain-side
/// backoff retries can always call `http_reopen` without racing against active-stream eviction.
const REOPEN_SPEC_TTL: Duration = Duration::from_secs(300);

const MAX_REOPEN_SPECS: usize = 512;

/// How long a finished stream waits for its reader.
pub(super) const FINISHED_STREAM_TTL: Duration = Duration::from_secs(120);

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

pub(super) struct ManagedHttpStream {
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
    pub(super) streams: Arc<Mutex<HashMap<String, Arc<ManagedHttpStream>>>>,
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
