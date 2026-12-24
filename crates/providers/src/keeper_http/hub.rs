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

use super::protocol::{KeeperHttpClient, KeeperHttpFrame, KeeperHttpOpen, CANCELLED};
use crate::stream::{
    event_contains, ByteChunkStream, ClientOptions, HttpTransport, ReqwestTransport, SseParser, CREDENTIAL_ECHOED,
    DEFAULT_ERROR_BODY_TIMEOUT,
};
use crate::BoxFuture;

/// Maximum raw SSE bytes retained in memory for deterministic mid-stream handoff replay (32 MiB).
pub const MAX_REPLAY_BUFFER_BYTES: usize = 32 * 1024 * 1024;

const ATTACH_CHANNEL_CAPACITY: usize = 32;

/// How long the request of a finished stream is kept, so that the server can have it sent again after a pause.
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

impl StreamBufferState {
    fn append(&mut self, bytes: Bytes) {
        let offset = self.total_bytes;
        self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);
        if self.total_bytes as usize > MAX_REPLAY_BUFFER_BYTES {
            self.replayable = false;
        }
        self.chunks.push((offset, bytes));
    }

    /// The rest of the chunk that holds `offset`.
    fn chunk_from(&self, offset: u64) -> Option<Bytes> {
        let next = self.chunks.partition_point(|(start, bytes)| start.saturating_add(bytes.len() as u64) <= offset);
        let (start, bytes) = self.chunks.get(next)?;
        Some(bytes.slice(offset.saturating_sub(*start) as usize..))
    }
}

pub(super) struct ManagedHttpStream {
    open_req: KeeperHttpOpen,
    state: Mutex<StreamBufferState>,
    notify: Notify,
    cancel: CancellationToken,
    /// Set when the reader has everything or nobody will read any more: the buffer can go.
    drained: CancellationToken,
    gen_hooks: Option<GenRefHooks>,
    released_gen: AtomicBool,
}

/// How far one attachment has read.
struct Reader {
    /// Which attachment this is; a newer one replaces it.
    attachment: u64,
    head_sent: bool,
    offset: u64,
    /// The deploy this reader has already told about its cut.
    fence_sent: Option<u64>,
}

enum NextFrame {
    Send(KeeperHttpFrame),
    /// Nothing follows this frame.
    Last(KeeperHttpFrame),
    Wait,
    /// Another attachment reads the stream now.
    Replaced,
}

/// Looks for the credentials of a request in the events of its answer. Whole events, not chunks: an echoed key can
/// straddle two reads.
struct EchoGuard {
    parser: SseParser,
    secrets: Vec<String>,
}

impl EchoGuard {
    fn finds_secret(&mut self, bytes: &[u8]) -> bool {
        if self.secrets.is_empty() {
            return false;
        }
        let events = self.parser.push_bytes(bytes).unwrap_or_default();
        events.iter().any(|event| self.secrets.iter().any(|key| event_contains(event, key)))
    }
}

impl ManagedHttpStream {
    /// Counts the request on its gateway generation until `release_gen_once`.
    fn new(open_req: KeeperHttpOpen, gen_hooks: Option<GenRefHooks>) -> Self {
        if let (Some(gen_id), Some(hooks)) = (&open_req.agy_gen_id, &gen_hooks) {
            (hooks.on_acquire)(gen_id);
        }
        let state = StreamBufferState {
            head: StreamHeadState::Pending,
            chunks: Vec::new(),
            total_bytes: 0,
            replayable: true,
            eof: false,
            body_error: None,
            attachment_gen: 0,
            fenced_deploy: None,
        };
        Self {
            open_req,
            state: Mutex::new(state),
            notify: Notify::new(),
            cancel: CancellationToken::new(),
            drained: CancellationToken::new(),
            gen_hooks,
            released_gen: AtomicBool::new(false),
        }
    }

    /// Changes the state and wakes the reader.
    fn update(&self, change: impl FnOnce(&mut StreamBufferState)) {
        change(&mut self.state.lock().unwrap());
        self.notify.notify_waiters();
    }

    /// Sends the request and buffers the answer until it ends, breaks off or is cancelled.
    async fn pump(&self, transport: Arc<dyn HttpTransport>) {
        let spec = self.open_req.to_spec();
        let mut echo_guard = EchoGuard { parser: SseParser::new(), secrets: spec.secrets() };
        let mut answer = match transport.post_sse(spec, self.cancel.clone()).await {
            Ok(answer) => answer,
            Err(err) => {
                let frame = KeeperHttpFrame::from_transport_err("head", err);
                return self.update(|st| st.head = StreamHeadState::Failed(frame));
            }
        };
        self.update(|st| st.head = StreamHeadState::Ready { status: answer.status, headers: Vec::new() });

        let idle_timeout = Duration::from_millis(self.open_req.idle_timeout_ms.max(1_000));
        let failure = loop {
            let next = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break KeeperHttpFrame::error("body", CANCELLED, false),
                _ = tokio::time::sleep(idle_timeout) => {
                    let message = format!("SSE stream idle timeout after {}s", idle_timeout.as_secs());
                    break KeeperHttpFrame::error("body", message, true);
                }
                item = next_chunk(&mut answer.stream) => item,
            };
            match next {
                Some(Ok(bytes)) if bytes.is_empty() => {}
                Some(Ok(bytes)) if echo_guard.finds_secret(&bytes) => {
                    break KeeperHttpFrame::error("body", CREDENTIAL_ECHOED, false);
                }
                Some(Ok(bytes)) => self.update(|st| st.append(bytes)),
                Some(Err(err)) => break KeeperHttpFrame::from_provider_err("body", err),
                None => return self.update(|st| st.eof = true),
            }
        };
        self.update(|st| st.body_error = Some(failure));
    }

    /// Takes over the stream from `offset`; the previous reader ends. A cut that was meant for it is lifted.
    fn new_reader(&self, offset: u64) -> Reader {
        let mut st = self.state.lock().unwrap();
        st.attachment_gen += 1;
        st.fenced_deploy = None;
        let attachment = st.attachment_gen;
        drop(st);
        self.notify.notify_waiters();
        Reader { attachment, head_sent: false, offset, fence_sent: None }
    }

    fn next_frame(&self, reader: &mut Reader) -> NextFrame {
        let st = self.state.lock().unwrap();
        if st.attachment_gen != reader.attachment {
            return NextFrame::Replaced;
        }
        // Set while the state is locked: from here on the stream can no longer be cut.
        let last = |frame| {
            self.drained.cancel();
            NextFrame::Last(frame)
        };
        if !reader.head_sent {
            match &st.head {
                StreamHeadState::Ready { status, headers } => {
                    reader.head_sent = true;
                    return NextFrame::Send(KeeperHttpFrame::Head { status: *status, headers: headers.clone() });
                }
                StreamHeadState::Failed(err) => return last(err.clone()),
                StreamHeadState::Pending => {}
            }
        }
        if let Some(deploy_id) = st.fenced_deploy {
            // Told once; then the reader waits until the cut is lifted or another attachment takes over.
            if reader.fence_sent.replace(deploy_id) == Some(deploy_id) {
                return NextFrame::Wait;
            }
            let offset = if reader.head_sent { reader.offset } else { 0 };
            return NextFrame::Send(KeeperHttpFrame::Fence { deploy_id, offset, head_received: reader.head_sent });
        }
        reader.fence_sent = None;
        if !reader.head_sent {
            return NextFrame::Wait;
        }
        if let Some(bytes) = st.chunk_from(reader.offset) {
            drop(st);
            let offset = reader.offset;
            reader.offset += bytes.len() as u64;
            let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return NextFrame::Send(KeeperHttpFrame::Chunk { offset, data_b64 });
        }
        if st.eof {
            return last(KeeperHttpFrame::Eof { total_bytes: st.total_bytes });
        }
        match &st.body_error {
            Some(err) => last(err.clone()),
            None => NextFrame::Wait,
        }
    }

    /// Stops the upstream request; nobody reads the rest.
    fn give_up(&self) {
        self.cancel.cancel();
        self.drained.cancel();
        self.notify.notify_waiters();
        self.release_gen_once();
    }

    fn release_gen_once(&self) {
        if !self.released_gen.swap(true, Ordering::AcqRel) {
            if let (Some(gen_id), Some(hooks)) = (&self.open_req.agy_gen_id, &self.gen_hooks) {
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
        let transport = (self.transport_factory)(&req);
        let entry = Arc::new(ManagedHttpStream::new(req, self.gen_hooks.clone()));
        self.streams.lock().unwrap().insert(id.clone(), Arc::clone(&entry));

        let streams = Arc::clone(&self.streams);
        let stream_id = id.clone();
        tokio::spawn(async move {
            entry.pump(transport).await;
            // The connection is closed: the gateway generation may end.
            entry.release_gen_once();
            // Keep the finished stream for a while: after a hot switch the new server still reads it.
            let _ = tokio::time::timeout(FINISHED_STREAM_TTL, entry.drained.cancelled()).await;
            streams.lock().unwrap().remove(&stream_id);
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
        let mut reader = entry.new_reader(from_offset);
        let (tx, rx) = mpsc::channel(ATTACH_CHANNEL_CAPACITY);
        let streams = Arc::clone(&self.streams);
        let reopen_specs = Arc::clone(&self.reopen_specs);
        let stream_id = stream_id.to_owned();
        tokio::spawn(async move {
            loop {
                let changed = entry.notify.notified();
                let (frame, last) = match entry.next_frame(&mut reader) {
                    NextFrame::Send(frame) => (frame, false),
                    NextFrame::Last(frame) => (frame, true),
                    NextFrame::Wait => {
                        changed.await;
                        continue;
                    }
                    NextFrame::Replaced => break,
                };
                if last {
                    // Before the frame goes out: the server may ask for the request again as soon as it has it.
                    retain_reopen_spec(&reopen_specs, &stream_id, entry.open_req.clone());
                }
                if tx.send(frame).await.is_err() {
                    break;
                }
                if last {
                    streams.lock().unwrap().remove(&stream_id);
                    break;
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

async fn next_chunk(stream: &mut ByteChunkStream) -> Option<Result<Bytes, ProviderError>> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}
