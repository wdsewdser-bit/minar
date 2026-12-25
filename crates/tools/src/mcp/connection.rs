//! One running server: requests, their replies, and its end.

use std::collections::{HashMap, VecDeque};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;

use super::{McpServerConfig, McpToolInfo};
use crate::jobs::CancelToken;
use crate::process_guard::{kill_child_bounded, terminate_tree};
use crate::process_tree::{JobObject, DEFAULT_CLEANUP_TIMEOUT};

const TEARDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const CALL_CANCELLED: &str = "CANCELLED: MCP tool call cancelled";
const STDIN_CLOSED: &str = "MCP stdin writer channel disconnected";

/// Why a request got no result.
pub(super) enum CallFailure {
    /// The server answered with an error, which this text describes.
    Rpc(String),
    /// The connection ended first, for this reason.
    Disconnected(String),
}

type Reply = Result<Value, CallFailure>;
type OnReply = Box<dyn FnOnce(Reply) + Send>;

/// A message of JSON-RPC as a line for the server. Only a request has an id.
fn message_line(id: Option<u64>, method: &str, params: Option<&Value>) -> String {
    #[derive(Serialize)]
    struct Message<'a> {
        jsonrpc: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        method: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        params: Option<&'a Value>,
    }
    let message = Message { jsonrpc: "2.0", id, method, params };
    serde_json::to_string(&message).expect("a JSON-RPC message is JSON") + "\n"
}

/// What the threads of the pipes share with the callers.
pub(super) struct Wire {
    alive: AtomicBool,
    end_reason: Mutex<Option<String>>,
    pending: Mutex<HashMap<u64, OnReply>>,
    /// Lines for the server; `None` closes its stdin.
    stdin: Mutex<Option<Sender<String>>>,
    /// The last lines the server wrote to stderr.
    pub(super) stderr: Mutex<VecDeque<String>>,
}

impl Wire {
    pub(super) fn new(stdin: Sender<String>) -> Self {
        Self {
            alive: AtomicBool::new(true),
            end_reason: Mutex::default(),
            pending: Mutex::default(),
            stdin: Mutex::new(Some(stdin)),
            stderr: Mutex::default(),
        }
    }

    pub(super) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Marks the connection as lost. The first reason counts, later errors only follow from it.
    pub(super) fn end(&self, reason: String) {
        self.end_reason.lock().expect("end_reason").get_or_insert(reason);
        self.alive.store(false, Ordering::Release);
    }

    pub(super) fn end_reason(&self) -> Option<String> {
        self.end_reason.lock().expect("end_reason").clone()
    }

    fn stdin(&self) -> Result<Sender<String>, String> {
        self.stdin.lock().expect("stdin").clone().ok_or_else(|| "MCP stdin writer closed".to_owned())
    }

    /// Hands a line to the thread that writes to the server, without waiting for a place in the queue.
    pub(super) fn queue(&self, line: String) -> Result<(), String> {
        self.stdin()?.try_send(line).map_err(|err| match err {
            TrySendError::Full(_) => "MCP stdin writer queue is full".to_owned(),
            TrySendError::Closed(_) => STDIN_CLOSED.to_owned(),
        })
    }

    /// Registers who waits for the reply to a new request.
    fn register(&self, id: u64, waiter: OnReply) -> Result<(), String> {
        let mut pending = self.pending.lock().expect("pending");
        // Who ends the connection empties `pending` after it is no longer alive: nobody is forgotten.
        if !self.is_alive() {
            let reason = self.end_reason().unwrap_or_else(|| "connection closed".to_owned());
            return Err(format!("MCP server disconnected: {reason}"));
        }
        pending.insert(id, waiter);
        Ok(())
    }

    /// Hands a reply to the request that waits for it, if there still is one.
    pub(super) fn reply(&self, id: u64, reply: Reply) {
        let waiter = self.pending.lock().expect("pending").remove(&id);
        if let Some(waiter) = waiter {
            waiter(reply);
        }
    }

    /// No request gets a reply any more.
    pub(super) fn fail_pending(&self, reason: &str) {
        for (_, waiter) in self.pending.lock().expect("pending").drain() {
            waiter(Err(CallFailure::Disconnected(reason.to_owned())));
        }
    }
}

/// A thread for one pipe, whose end can be awaited with a limit.
pub(super) struct PipeThread {
    handle: JoinHandle<()>,
    done: mpsc::Receiver<()>,
}

impl PipeThread {
    pub(super) fn spawn(name: String, work: impl FnOnce() + Send + 'static) -> Result<Self, String> {
        let (alive, done) = mpsc::sync_channel::<()>(0);
        let thread = std::thread::Builder::new().name(name.clone()).spawn(move || {
            let _alive = alive;
            work();
        });
        match thread {
            Ok(handle) => Ok(Self { handle, done }),
            Err(err) => Err(format!("failed to spawn thread {name}: {err}")),
        }
    }

    /// `false` if the thread is stuck in its pipe at the deadline. Then it is left alone.
    pub(super) fn join_until(self, deadline: Instant) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        let ended = self.done.recv_timeout(left) != Err(mpsc::RecvTimeoutError::Timeout);
        if ended {
            let _ = self.handle.join();
        }
        ended
    }
}

pub(super) struct LiveStdioConnection {
    pub(super) config: McpServerConfig,
    pub(super) pid: u32,
    pub(super) wire: Arc<Wire>,
    pub(super) tools: Vec<McpToolInfo>,
    pub(super) instructions: Option<String>,
    next_id: AtomicU64,
    /// Gone after the first teardown: a second one must not kill by a PID that may have a new owner.
    pub(super) process: Mutex<Option<(Child, Option<Arc<JobObject>>)>>,
    threads: Mutex<Vec<PipeThread>>,
}

impl LiveStdioConnection {
    pub(super) fn new(
        config: McpServerConfig,
        child: Child,
        job: Option<Arc<JobObject>>,
        wire: Arc<Wire>,
        threads: Vec<PipeThread>,
    ) -> Self {
        Self {
            config,
            pid: child.id(),
            wire,
            tools: Vec::new(),
            instructions: None,
            next_id: AtomicU64::new(1),
            process: Mutex::new(Some((child, job))),
            threads: Mutex::new(threads),
        }
    }

    pub(super) fn is_alive(&self) -> bool {
        self.wire.is_alive()
    }

    /// `reason` and the last lines the server wrote to stderr, about 2 KB of them: a crash is explained there.
    pub(super) fn explain(&self, reason: &str) -> String {
        const LIMIT: usize = 2048;
        let lines = self.wire.stderr.lock().expect("stderr");
        let mut size = 0;
        let mut tail: Vec<&str> = lines
            .iter()
            .rev()
            .map(|line| &line[..line.floor_char_boundary(LIMIT)])
            .take_while(|line| {
                size += line.len();
                size <= LIMIT
            })
            .collect();
        tail.reverse();
        if tail.is_empty() {
            reason.to_owned()
        } else {
            format!("{reason}; stderr: {}", tail.join("\n"))
        }
    }

    pub(super) fn notify(&self, method: &str, params: Option<&Value>) -> Result<(), String> {
        self.wire.queue(message_line(None, method, params))
    }

    /// Nobody waits for the reply to this request any more.
    pub(super) fn forget(&self, id: u64) {
        self.wire.pending.lock().expect("pending").remove(&id);
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends a request and returns its id and where its reply will arrive.
    pub(super) async fn request(
        &self,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> Result<(u64, oneshot::Receiver<Reply>), String> {
        let id = self.next_id();
        let (tx, rx) = oneshot::channel();
        self.wire.register(
            id,
            Box::new(move |reply| {
                let _ = tx.send(reply);
            }),
        )?;
        let sent = async {
            let stdin = self.wire.stdin()?;
            tokio::select! {
                biased;
                sent = stdin.send(message_line(Some(id), method, Some(params))) => {
                    sent.map_err(|_| STDIN_CLOSED.to_owned())
                }
                _ = cancel.cancelled() => Err(CALL_CANCELLED.to_owned()),
                _ = tokio::time::sleep(self.config.timeout()) => {
                    Err("MCP stdin writer timed out (backpressure)".to_owned())
                }
            }
        };
        sent.await.inspect_err(|_| self.forget(id))?;
        Ok((id, rx))
    }

    /// Sends a request and waits for its reply, for a thread without an async runtime.
    pub(super) fn request_blocking(
        &self,
        method: &str,
        params: &Value,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Value, String> {
        let timeout = self.config.timeout();
        let deadline = Instant::now() + timeout;
        let id = self.next_id();
        let (tx, rx) = mpsc::sync_channel(1);
        self.wire.register(
            id,
            Box::new(move |reply| {
                let _ = tx.send(reply);
            }),
        )?;
        let wait = || loop {
            if cancelled() {
                return Err("MCP probe cancelled".to_owned());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("MCP request '{method}' timed out after {}s", timeout.as_secs()));
            }
            let lost = match rx.recv_timeout(left.min(Duration::from_millis(100))) {
                Ok(Ok(value)) => return Ok(value),
                Ok(Err(CallFailure::Rpc(text))) => return Err(text),
                Ok(Err(CallFailure::Disconnected(reason))) => reason,
                Err(mpsc::RecvTimeoutError::Disconnected) => "channel closed".to_owned(),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            };
            return Err(format!("MCP request '{method}' failed: {}", self.explain(&lost)));
        };
        let result = self.wire.queue(message_line(Some(id), method, Some(params))).and_then(|()| wait());
        self.forget(id);
        result
    }

    /// Ends the server with all its processes. Dropping the connection does it as well.
    pub(super) fn teardown(&self) {
        self.wire.alive.store(false, Ordering::Release);
        *self.wire.stdin.lock().expect("stdin") = None;
        self.wire.fail_pending("MCP server shut down");
        let process = self.process.lock().expect("process").take();
        if let Some((mut child, job)) = process {
            let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
            // Without a Job the tree walk must run while the child handle still pins the PID.
            terminate_tree(job.as_deref(), self.pid, 1, deadline);
            kill_child_bounded(&mut child, deadline);
        }
        let threads = std::mem::take(&mut *self.threads.lock().expect("threads"));
        let deadline = Instant::now() + TEARDOWN_JOIN_TIMEOUT;
        for thread in threads {
            thread.join_until(deadline);
        }
    }
}

impl Drop for LiveStdioConnection {
    fn drop(&mut self) {
        self.teardown();
    }
}
