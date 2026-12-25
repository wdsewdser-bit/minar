//! Requests to a running bridge process and the frames it sends.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::super::protocol::classify_claude_error;
use super::super::session::CACHE_PREFIX_CHANGED;
use super::quota::{update_quota_cache, QuotaCache};
use super::SpawnedClaudeBridge;

#[cfg(test)]
use harness_types::{BackendEvent, ModelEvent};

#[cfg(test)]
use super::super::protocol::ClaudeStreamParser;

pub(crate) enum BridgeOutputFrame {
    Event(Value),
    StdoutClosed(Option<String>),
}

pub(crate) type RpcResult = Result<Value, ProviderError>;

pub(crate) type TurnChannel = (u64, mpsc::UnboundedSender<BridgeOutputFrame>);

type PendingRpcs = Mutex<HashMap<String, oneshot::Sender<RpcResult>>>;

/// One request line on its way to the bridge.
pub(crate) struct StdinFrame {
    rpc_id: String,
    op: String,
    line: String,
}

/// Writes requests on a thread of its own: once Node stops reading, a frame larger than the pipe
/// buffer blocks until the process is gone, and an async worker must not wait for that.
fn spawn_stdin_writer(
    mut stdin: Box<dyn Write + Send>,
    pending: Arc<PendingRpcs>,
) -> std::sync::mpsc::Sender<StdinFrame> {
    let (tx, rx) = std::sync::mpsc::channel::<StdinFrame>();
    std::thread::spawn(move || {
        for frame in rx {
            // The caller gave up while the frame was still queued: do not act on it later.
            if !pending.lock().expect("pending_rpcs").contains_key(&frame.rpc_id) {
                continue;
            }
            let Err(e) = stdin.write_all(frame.line.as_bytes()).and_then(|_| stdin.flush()) else { continue };
            if let Some(reply) = pending.lock().expect("pending_rpcs").remove(&frame.rpc_id) {
                let _ = reply.send(Err(ProviderError::Transport {
                    message: format!("failed to write RPC {} to claude-bridge: {e}", frame.op),
                    retryable: true,
                }));
            }
        }
    });
    tx
}

/// Withdraws a request when its caller leaves, by timeout or by dropping the future. A stale
/// entry would make every later hot handoff of this process look unsafe.
struct PendingRpc<'a> {
    rpcs: &'a PendingRpcs,
    id: String,
}

impl Drop for PendingRpc<'_> {
    fn drop(&mut self) {
        self.rpcs.lock().expect("pending_rpcs").remove(&self.id);
    }
}

/// Counts the kills in progress, no matter which thread runs them or who waits. `ClaudeBridge::shutdown`
/// waits for all of them: the service exits right after it, and an unfinished kill leaves the process behind.
#[derive(Clone, Default)]
pub(crate) struct RunningKills(Arc<watch::Sender<()>>);

impl RunningKills {
    /// The kill counts as running until the returned value is dropped.
    pub(crate) fn begin(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }

    pub(crate) async fn finished(&self) {
        self.0.closed().await;
    }
}

pub(crate) struct BridgeProcessClient {
    pub(crate) stdin: std::sync::mpsc::Sender<StdinFrame>,
    pub(crate) pending_rpcs: Arc<PendingRpcs>,
    pub(crate) active_turn_tx: Arc<Mutex<Option<TurnChannel>>>,
    pub(crate) kill_fn: Arc<dyn Fn() + Send + Sync>,
    pub(crate) kills: RunningKills,
    pub(crate) closed: Arc<AtomicBool>,
    pub(crate) req_seq: AtomicU64,
    // A planned detach closes the IPC attachment, never the keeper-owned process.
    pub(crate) detached: AtomicBool,
    pub(crate) terminated: Mutex<bool>,
}

impl BridgeProcessClient {
    pub(crate) fn start(spawned: SpawnedClaudeBridge, quota: Arc<Mutex<QuotaCache>>, kills: RunningKills) -> Arc<Self> {
        Self::start_with_channel(spawned, quota, kills, None, 1)
    }

    pub(crate) fn start_with_channel(
        spawned: SpawnedClaudeBridge,
        quota: Arc<Mutex<QuotaCache>>,
        kills: RunningKills,
        channel: Option<TurnChannel>,
        next_rpc: u64,
    ) -> Arc<Self> {
        let pending_rpcs: Arc<PendingRpcs> = Arc::default();
        let active_turn_tx: Arc<Mutex<Option<TurnChannel>>> = Arc::new(Mutex::new(channel));
        let closed = Arc::new(AtomicBool::new(false));

        let client = Arc::new(Self {
            stdin: spawn_stdin_writer(spawned.stdin, Arc::clone(&pending_rpcs)),
            pending_rpcs: Arc::clone(&pending_rpcs),
            active_turn_tx: Arc::clone(&active_turn_tx),
            kill_fn: spawned.kill,
            kills,
            closed: Arc::clone(&closed),
            detached: AtomicBool::new(false),
            req_seq: AtomicU64::new(next_rpc),
            terminated: Mutex::new(false),
        });

        let stdout = spawned.stdout;
        std::thread::spawn(move || {
            let mut eof_detail: Option<String> = None;
            for line in crate::child_output::lines(stdout) {
                match line {
                    Ok(line) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            eprintln!("[claude-bridge] malformed stdout frame ({} bytes)", trimmed.len());
                            continue;
                        };
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        if msg_type == "response" {
                            if let Some(id) = val.get("id").and_then(Value::as_str) {
                                let tx = pending_rpcs.lock().expect("pending_rpcs").remove(id);
                                if let Some(tx) = tx {
                                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                                    if ok {
                                        let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                                    } else {
                                        let err = val.get("error").unwrap_or(&Value::Null);
                                        let code = err.get("code").and_then(Value::as_str).unwrap_or("BRIDGE_ERROR");
                                        let msg =
                                            err.get("message").and_then(Value::as_str).unwrap_or("Bridge RPC failed");
                                        let mapped = if code == "KEEPALIVE_PREFIX_CHANGED" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: CACHE_PREFIX_CHANGED.into(),
                                            }
                                        } else if code == "REWIND_UNAVAILABLE" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: format!("rewind_to: {msg}"),
                                            }
                                        } else if code == "NO_TRANSPORT_AVAILABLE" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: format!("claude_bridge: {msg}"),
                                            }
                                        } else if code == "UNSAFE_REWIND_ANCHOR" {
                                            ProviderError::Protocol { message: format!("[{code}] {msg}") }
                                        } else {
                                            classify_claude_error(&format!("[{code}] {msg}"), false)
                                        };
                                        let _ = tx.send(Err(mapped));
                                    }
                                }
                            }
                        } else if msg_type == "event" && val["event"] == "quota" {
                            update_quota_cache(&quota, &val["data"]);
                        } else if msg_type == "event" {
                            if let Some((_, tx)) = active_turn_tx.lock().expect("active_turn_tx").as_ref() {
                                let _ = tx.send(BridgeOutputFrame::Event(val));
                            } else if val["event"] != "state_changed" {
                                eprintln!("[claude-bridge] event outside active turn: {}", val["event"]);
                            }
                        }
                    }
                    Err(e) => {
                        eof_detail = Some(format!("claude-bridge stdout read error: {e}"));
                        break;
                    }
                }
            }
            closed.store(true, Ordering::Release);
            let pending: Vec<_> = pending_rpcs.lock().expect("pending_rpcs").drain().collect();
            for (_, tx) in pending {
                let _ = tx.send(Err(ProviderError::Transport {
                    message: eof_detail
                        .clone()
                        .unwrap_or_else(|| "claude-bridge exited before RPC response".to_owned()),
                    retryable: true,
                }));
            }
            if let Some((_, tx)) = active_turn_tx.lock().expect("active_turn_tx").take() {
                let _ = tx.send(BridgeOutputFrame::StdoutClosed(eof_detail));
            }
        });

        client
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn install_turn_channel(
        &self,
    ) -> Result<(u64, mpsc::UnboundedReceiver<BridgeOutputFrame>), ProviderError> {
        let mut slot = self.active_turn_tx.lock().expect("active_turn_tx");
        if slot.is_some() {
            return Err(ProviderError::Protocol {
                message: "claude-bridge still has an active turn channel".to_owned(),
            });
        }
        let owner = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        *slot = Some((owner, tx));
        Ok((owner, rx))
    }

    pub(crate) fn clear_turn_channel(&self, owner: u64) {
        let mut slot = self.active_turn_tx.lock().expect("active_turn_tx");
        if slot.as_ref().is_some_and(|(id, _)| *id == owner) {
            *slot = None;
        }
    }

    pub(crate) fn contract() -> &'static Value {
        static CONTRACT: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        CONTRACT.get_or_init(|| {
            serde_json::from_str(include_str!("../../../../../bridge/claude/protocol.json"))
                .expect("Claude bridge contract")
        })
    }

    pub(crate) fn protocol_version() -> &'static str {
        Self::contract()["version"].as_str().expect("protocol version")
    }

    pub(crate) fn check_protocol(result: Value) -> Result<Value, ProviderError> {
        // Legacy injected runners predate version negotiation.
        if let Some(version) = result.get("protocol_version") {
            if version.as_str() != Some(Self::protocol_version()) {
                return Err(ProviderError::Protocol {
                    message: format!(
                        "Claude bridge protocol mismatch: expected {}, received {version}",
                        Self::protocol_version()
                    ),
                });
            }
        }
        Ok(result)
    }

    pub(crate) async fn call_rpc(&self, op: &str, params: Value, timeout: Duration) -> Result<Value, ProviderError> {
        if self.is_closed() {
            return Err(ProviderError::Transport {
                message: "claude-bridge process is already closed".to_owned(),
                retryable: true,
            });
        }
        if !Self::contract()["operations"].as_array().unwrap().iter().any(|name| name == op) {
            return Err(ProviderError::Protocol { message: format!("Unknown Claude bridge operation: {op}") });
        }
        let id = format!("req-{}", self.req_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending_rpcs.lock().expect("pending_rpcs").insert(id.clone(), tx);
        let request = PendingRpc { rpcs: &self.pending_rpcs, id };

        let line = format!(
            "{}\n",
            json!({
                "id": request.id,
                "op": op,
                "protocol_version": Self::protocol_version(),
                "params": params,
            })
        );
        // A write error arrives as the reply. The writer only ends with this client.
        let _ = self.stdin.send(StdinFrame { rpc_id: request.id.clone(), op: op.to_owned(), line });

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) if op == "initialize" => res.and_then(Self::check_protocol),
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ProviderError::Transport {
                message: format!("claude-bridge closed while awaiting {op}"),
                retryable: true,
            }),
            Err(_) => Err(ProviderError::Transport {
                message: format!("claude-bridge RPC {op} timed out after {:?}", timeout),
                retryable: true,
            }),
        }
    }

    /// Asks the bridge to stop the current turn. Nobody waits for the reply: the caller's loop
    /// must stay able to take a second cancel, which kills a bridge that no longer answers.
    pub(crate) fn interrupt(self: &Arc<Self>, reason: &'static str, timeout: Duration) {
        let client = Arc::clone(self);
        tokio::spawn(async move {
            let _ = client.call_rpc("interrupt", json!({ "reason": reason }), timeout).await;
        });
    }

    /// Kills the process tree and returns once it is gone, without blocking an async worker.
    pub(crate) async fn kill(self: &Arc<Self>) {
        let _ = tokio::task::spawn_blocking(self.kill_work()).await;
    }

    /// Starts the kill for a caller that cannot wait; a later `kill` still waits until the tree is gone.
    pub(crate) fn kill_detached(self: &Arc<Self>) {
        std::thread::spawn(self.kill_work());
    }

    fn kill_work(self: &Arc<Self>) -> impl FnOnce() + Send + 'static {
        self.closed.store(true, Ordering::Release);
        let client = Arc::clone(self);
        let running = self.kills.begin();
        move || {
            client.kill_blocking();
            drop(running);
        }
    }

    /// Can take two seconds. Only for threads that may block.
    pub(crate) fn kill_blocking(&self) {
        self.closed.store(true, Ordering::Release);
        // A second caller must wait for the first kill-and-reap, not just its start.
        let mut terminated = self.terminated.lock().expect("process termination");
        if !*terminated && !self.detached.load(Ordering::Acquire) {
            (self.kill_fn)();
            *terminated = true;
        }
    }
}

#[test]
fn bridge_contract_and_truncation() {
    let contract: Value = serde_json::from_str(include_str!("../../../../../bridge/claude/protocol.json")).unwrap();
    let node = include_str!("../../../../../bridge/claude/main.mjs");
    let ops: Vec<_> =
        node.lines().filter_map(|l| l.trim().strip_prefix("case \"")?.split_once("\":").map(|p| p.0)).collect();
    assert_eq!(json!(ops), contract["operations"]);
    assert!(matches!(
        BridgeProcessClient::check_protocol(json!({"protocol_version":"wrong"})),
        Err(ProviderError::Protocol { .. })
    ));
    let mut parser = ClaudeStreamParser::new().with_defer_finished(true);
    parser.feed_value(&json!({"type":"result","subtype":"success","stop_reason":"max_tokens"}));
    parser.feed_value(&json!({"type":"event","event":"turn_completed","data":{"is_error":false}}));
    let events = parser.flush_on_idle();
    assert!(events.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished {finish_reason, native_finish_reason: Some(raw)})) if finish_reason == "length" && raw == "max_tokens")));
}

impl Drop for BridgeProcessClient {
    fn drop(&mut self) {
        if *self.terminated.get_mut().expect("process termination") || self.detached.load(Ordering::Acquire) {
            return;
        }
        // The last owner is usually an async task, and its worker must not wait for the tree.
        let kill = Arc::clone(&self.kill_fn);
        let running = self.kills.begin();
        std::thread::spawn(move || {
            kill();
            drop(running);
        });
    }
}

// Owns the installed channel until the background turn task takes over. Dropping
// run_turn while send_turn is awaiting its response must also stop the query: the
// request may already have been accepted, even though its acknowledgement is lost.
pub(crate) struct StartingClaudeTurn {
    pub(crate) client: Arc<BridgeProcessClient>,
    pub(crate) channel_owner: u64,
    pub(crate) tool_cancel: CancellationToken,
    pub(crate) armed: bool,
}

impl Drop for StartingClaudeTurn {
    fn drop(&mut self) {
        if self.armed {
            self.tool_cancel.cancel();
            self.client.kill_detached();
            self.client.clear_turn_channel(self.channel_owner);
        }
    }
}
