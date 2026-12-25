//! One running server: requests, their replies, and its end.

use std::collections::{HashMap, VecDeque};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

use super::{McpServerConfig, McpToolInfo};
use crate::jobs::CancelToken;
use crate::process_tree::{JobObject, DEFAULT_CLEANUP_TIMEOUT};

const TEARDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub(super) struct McpRpcError {
    pub(super) code: i64,
    pub(super) message: String,
    pub(super) data: Option<Value>,
}

impl McpRpcError {
    pub(super) fn format(&self) -> String {
        match &self.data {
            Some(data) if !data.is_null() => {
                format!("MCP RPC error {}: {} ({data})", self.code, self.message)
            }
            _ => format!("MCP RPC error {}: {}", self.code, self.message),
        }
    }
}

/// Why a request got no result.
pub(super) enum CallFailure {
    /// The server answered with an error.
    Rpc(McpRpcError),
    /// The connection ended first, for this reason.
    Disconnected(String),
}

type Reply = Result<Value, CallFailure>;

pub(super) enum PendingReply {
    Async(oneshot::Sender<Reply>),
    Sync(mpsc::SyncSender<Reply>),
}

impl PendingReply {
    pub(super) fn send(self, value: Reply) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(value);
            }
            Self::Sync(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

pub(super) struct LiveStdioConnection {
    pub(super) config: McpServerConfig,
    pub(super) pid: u32,
    pub(super) next_id: AtomicU64,
    pub(super) alive: Arc<AtomicBool>,
    pub(super) torn_down: AtomicBool,
    pub(super) disconnect_reason: Arc<Mutex<Option<String>>>,
    pub(super) pending: Arc<Mutex<HashMap<u64, PendingReply>>>,
    pub(super) stdin_tx: Arc<Mutex<Option<tokio::sync::mpsc::Sender<String>>>>,
    pub(super) child: Mutex<Option<Child>>,
    pub(super) job: Mutex<Option<Arc<JobObject>>>,
    pub(super) stderr_lines: Arc<Mutex<VecDeque<String>>>,
    pub(super) threads: Mutex<Vec<(JoinHandle<()>, mpsc::Receiver<()>)>>,
    pub(super) tools: Vec<McpToolInfo>,
    pub(super) instructions: Option<String>,
}

impl LiveStdioConnection {
    pub(super) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// `reason` and the last lines the server wrote to stderr, about 2 KB of them: a crash is explained there.
    pub(super) fn explain(&self, reason: &str) -> String {
        const LIMIT: usize = 2048;
        let lines = self.stderr_lines.lock().expect("stderr_lines");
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

    fn serialize_line(value: &Value) -> Result<String, String> {
        let mut line =
            serde_json::to_string(value).map_err(|e| format!("failed to serialize MCP JSON-RPC message: {e}"))?;
        line.push('\n');
        Ok(line)
    }

    fn clone_stdin_tx(&self) -> Result<tokio::sync::mpsc::Sender<String>, String> {
        let tx_guard = self.stdin_tx.lock().expect("stdin_tx");
        tx_guard.as_ref().cloned().ok_or_else(|| "MCP stdin writer closed".to_owned())
    }

    pub(super) fn try_send_notification(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        let line = Self::serialize_line(&msg)?;
        let tx = self.clone_stdin_tx()?;
        match tx.try_send(line) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err("MCP stdin writer queue is full".to_owned()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err("MCP stdin writer channel disconnected".to_owned())
            }
        }
    }

    pub(super) fn send_notification_blocking(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.write_json_line_blocking(&msg, timeout, cancelled)
    }

    pub(super) async fn send_request_rx_async(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(u64, oneshot::Receiver<Reply>), String> {
        if !self.is_alive() {
            let reason = self
                .disconnect_reason
                .lock()
                .expect("disconnect_reason")
                .clone()
                .unwrap_or_else(|| "connection closed".to_owned());
            return Err(format!("MCP server disconnected: {reason}"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().expect("pending");
            if !self.is_alive() {
                return Err("MCP server disconnected".to_owned());
            }
            pending.insert(id, PendingReply::Async(tx));
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json_line_async(&payload, timeout, cancel).await {
            self.pending.lock().expect("pending").remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    fn send_request_rx_blocking(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(u64, mpsc::Receiver<Reply>), String> {
        if !self.is_alive() {
            let reason = self
                .disconnect_reason
                .lock()
                .expect("disconnect_reason")
                .clone()
                .unwrap_or_else(|| "connection closed".to_owned());
            return Err(format!("MCP server disconnected: {reason}"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut pending = self.pending.lock().expect("pending");
            if !self.is_alive() {
                return Err("MCP server disconnected".to_owned());
            }
            pending.insert(id, PendingReply::Sync(tx));
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json_line_blocking(&payload, timeout, cancelled) {
            self.pending.lock().expect("pending").remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    pub(super) fn call_blocking(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        let (id, rx) = self.send_request_rx_blocking(method, params, timeout, cancelled)?;
        loop {
            if cancelled() {
                self.pending.lock().expect("pending").remove(&id);
                return Err("MCP probe cancelled".to_owned());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.pending.lock().expect("pending").remove(&id);
                return Err(format!("MCP request '{method}' timed out after {}s", timeout.as_secs()));
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(Ok(val)) => return Ok(val),
                Ok(Err(CallFailure::Rpc(err))) => return Err(err.format()),
                Ok(Err(CallFailure::Disconnected(reason))) => {
                    return Err(format!("MCP request '{method}' failed: {}", self.explain(&reason)));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("MCP request '{method}' failed: {}", self.explain("channel closed")));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    async fn write_json_line_async(
        &self,
        value: &Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        let line = Self::serialize_line(value)?;
        let tx = self.clone_stdin_tx()?;
        match tx.try_send(line) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err("MCP stdin writer channel disconnected".to_owned())
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(line)) => {
                if cancel.is_cancelled() {
                    return Err("CANCELLED: MCP tool call cancelled".to_owned());
                }
                let notify = Arc::new(Notify::new());
                let notify_hook = Arc::clone(&notify);
                let _guard = cancel.on_cancel(move || notify_hook.notify_one());
                tokio::select! {
                    _ = async {
                        let notified = notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if cancel.is_cancelled() { return; }
                        notified.await;
                    } => Err("CANCELLED: MCP tool call cancelled".to_owned()),
                    _ = tokio::time::sleep(timeout) => {
                        Err("MCP stdin writer timed out (backpressure)".to_owned())
                    }
                    res = tx.send(line) => {
                        res.map_err(|_| "MCP stdin writer channel disconnected".to_owned())
                    }
                }
            }
        }
    }

    fn write_json_line_blocking(
        &self,
        value: &Value,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut line = Self::serialize_line(value)?;
        let tx = self.clone_stdin_tx()?;
        let deadline = Instant::now() + timeout;
        loop {
            match tx.try_send(line) {
                Ok(()) => return Ok(()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return Err("MCP stdin writer channel disconnected".to_owned());
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                    line = returned;
                    if cancelled() {
                        return Err("MCP probe cancelled".to_owned());
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err("MCP stdin writer timed out (backpressure)".to_owned());
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(5)));
                }
            }
        }
    }

    pub(super) fn teardown(&self) {
        // Drop runs teardown again after an explicit call; the repeat must be a no-op.
        if self.torn_down.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(test)]
        super::tests::TEARDOWN_RUNS.with(|c| c.set(c.get() + 1));
        self.alive.store(false, Ordering::Release);
        {
            let mut guard = self.stdin_tx.lock().expect("stdin_tx");
            *guard = None;
        }
        {
            let mut pending = self.pending.lock().expect("pending");
            for (_, tx) in pending.drain() {
                tx.send(Err(CallFailure::Disconnected("MCP server shut down".to_owned())));
            }
        }
        let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
        let job = self.job.lock().expect("job").take();
        let mut child = self.child.lock().expect("child").take();
        // Without a Job the tree walk must run while the child handle still pins the PID.
        if job.is_some() || child.is_some() {
            crate::process_guard::terminate_tree(job.as_deref(), self.pid, 1, deadline);
        }
        if let Some(child) = child.as_mut() {
            crate::process_guard::kill_child_bounded(child, deadline);
        }
        let threads = std::mem::take(&mut *self.threads.lock().expect("threads"));
        let join_deadline = Instant::now() + TEARDOWN_JOIN_TIMEOUT;
        for (handle, done_rx) in threads {
            let _ = join_thread_bounded(handle, done_rx, join_deadline);
        }
    }
}

impl Drop for LiveStdioConnection {
    fn drop(&mut self) {
        self.teardown();
    }
}

pub(super) fn join_thread_bounded(handle: JoinHandle<()>, done_rx: mpsc::Receiver<()>, deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match done_rx.recv_timeout(remaining) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            true
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Detach stuck reader/writer thread rather than hanging teardown forever.
            drop(handle);
            false
        }
    }
}
