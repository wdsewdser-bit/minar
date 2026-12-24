use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures_core::Stream;
use harness_types::{BackendEvent, ProviderError, RequestCapabilities, ThinkingLevel};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use super::config::*;
use super::process::*;
use super::protocol::ClaudeStreamParser;
pub(super) struct PendingRewind {
    pub(super) native_session_id: String,
    pub(super) resume_session_at: String,
    pub(super) system_squash: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ClaudeCacheBaseline {
    pub native_id: String,
    pub channel: ClaudeChannel,
    pub(super) recipe: CacheRecipe,
}

// Whitelist what can reach durable storage. Env, prompts, tools and RPC params
// never pass this boundary; only hashes and scalar reconstruction inputs do.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CacheRecipe {
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) max_thinking_tokens: Option<u64>,
    pub(super) ttl: Option<String>,
    pub(super) servers: Vec<CacheServer>,
    pub(super) system_digest: String,
    pub(super) options_digest: String,
    pub(super) mcp_digest: Option<String>,
    pub(super) transcript_digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CacheServer {
    pub(super) name: String,
    pub(super) always_load: bool,
}

pub const CACHE_PREFIX_CHANGED: &str = "cache_prefix_changed";

pub(super) struct ClaudeSessionEntry {
    pub(super) cache_baseline: Mutex<Option<ClaudeCacheBaseline>>,
    pub(super) state: tokio::sync::Mutex<ClaudeSessionState>,
    // Readable even while a turn holds the async state lock during RPC startup.
    pub(super) tail_strip_guard: Mutex<TailStripGuard>,
}

impl ClaudeSessionEntry {
    pub(super) fn apply_capabilities(&self, mut caps: RequestCapabilities) -> RequestCapabilities {
        if self.tail_strip_guard.lock().expect("tail_strip_guard").is_degraded() {
            caps.can_tail_strip_thinking = false;
            caps.thinking_counts_in_later_input = true;
        }
        caps
    }
}

pub(super) struct ClaudeSessionState {
    pub(super) model_id: String,
    pub(super) thinking: ThinkingLevel,
    pub(super) workspace_root: String,
    pub(super) system_layers: Vec<String>,
    pub(super) claude_session_id: Option<String>,
    pub(super) safe_rewind_anchors: Vec<String>,
    pub(super) last_safe_rewind_anchor: Option<String>,
    pub(super) last_assistant_uuid: Option<String>,
    pub(super) pending_rewind: Option<PendingRewind>,
    pub(super) start_gate: Arc<tokio::sync::Mutex<()>>,
    pub(super) pending_warnings: Vec<ClaudeSelfCheckWarning>,
    pub(super) emitted_startup_warnings: bool,
    pub(super) process: Option<Arc<BridgeProcessClient>>,
    pub(super) process_channel: ClaudeChannel,
    // Set only on adoption; never pushed into a hot handoff manifest.
    pub(super) adopted_bridge: Option<AdoptedBridge>,
    pub(super) process_selfcheck: Option<ClaudeSelfCheckReport>,
    pub(super) mcp_config_file: Option<PathBuf>,
}

#[derive(Default)]
pub(super) struct AdoptedBridge {
    // Compatibility with the protocol-6 bridge already deployed: status has no
    // readiness field. Observe SDK task evidence on the remaining stream.
    pub(super) sdk_work: HashMap<String, LegacySdkWork>,
}

#[derive(Default)]
pub(super) struct LegacySdkWork {
    tasks: HashSet<String>,
    untracked_agents: bool,
    observed_snapshot: bool,
}

impl AdoptedBridge {
    pub(super) fn observe(&mut self, frame: &Value) {
        if frame["event"] != "stream_message" {
            return;
        }
        let msg = &frame["data"];
        let Some(native) = msg["session_id"].as_str() else { return };
        let work = self.sdk_work.entry(native.to_owned()).or_default();
        match (msg["type"].as_str(), msg["subtype"].as_str()) {
            (Some("system"), Some("background_tasks_changed")) => {
                if let Some(tasks) = msg["tasks"].as_array() {
                    work.tasks = tasks.iter().filter_map(|task| task["task_id"].as_str().map(str::to_owned)).collect();
                    work.observed_snapshot = true;
                    work.untracked_agents = false;
                }
            }
            (Some("system"), Some("task_started" | "task_updated")) => {
                if let Some(id) = msg["task_id"].as_str().filter(|_| {
                    (msg["subtype"] == "task_started" && msg["is_backgrounded"].as_bool() != Some(false))
                        || msg["patch"]["is_backgrounded"] == true
                }) {
                    work.tasks.insert(id.to_owned());
                }
            }
            (Some("system"), Some("task_notification")) => {
                if let Some(id) = msg["task_id"].as_str() {
                    work.tasks.remove(id);
                }
            }
            (Some("result"), _) if !work.observed_snapshot => {
                let stats = &msg["subagent_stats"];
                let background = stats["started_in_background"].as_u64().unwrap_or(0);
                // Aggregate completion counts mix foreground and background agents,
                // so only the whole population being settled proves this is clear.
                let settled = ["completed", "failed"].into_iter().filter_map(|key| stats[key].as_u64()).sum::<u64>()
                    + ["parent", "user", "system"]
                        .into_iter()
                        .filter_map(|key| stats["killed"][key].as_u64())
                        .sum::<u64>();
                if background > 0 && settled < stats["spawned"].as_u64().unwrap_or(background) {
                    work.untracked_agents = true;
                }
            }
            _ => {}
        }
    }

    pub(super) fn legacy_ready(&self, status: &Value) -> bool {
        status["state"] == "Idle"
            && self.sdk_work.values().all(|work| work.tasks.is_empty() && !work.untracked_agents)
            && ["requests", "open_tools"]
                .into_iter()
                .all(|key| status["pending"][key].as_array().is_some_and(Vec::is_empty))
    }
}

#[cfg(test)]
#[test]
fn adopted_legacy_bridge_requires_terminal_sdk_work() {
    let mut bridge = AdoptedBridge::default();
    let status = json!({"state":"Idle", "pending":{"requests":[], "open_tools":[]}});
    let frame = |sid: &str, mut data: Value| {
        data["session_id"] = json!(sid);
        json!({"event":"stream_message", "data":data})
    };
    assert!(bridge.legacy_ready(&status));
    assert!(!bridge.legacy_ready(&json!({"state":"Idle", "pending":{"requests":["ongoing"],"open_tools":[]}})));
    bridge.observe(&frame(
        "old-window",
        json!({"type":"result","subagent_stats":{
        "started_in_background":1,"spawned":2,"completed":1}}),
    ));
    bridge.observe(&frame("new-window", json!({"type":"system","subtype":"background_tasks_changed","tasks":[]})));
    assert!(!bridge.legacy_ready(&status), "another window cannot clear unfinished old tasks");
    bridge.observe(&frame(
        "old-window",
        json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"one"}]}),
    ));
    assert!(!bridge.legacy_ready(&status));
    bridge.observe(&frame("old-window", json!({"type":"system","subtype":"task_notification","task_id":"one"})));
    assert!(bridge.legacy_ready(&status));
}

impl ClaudeSessionState {
    /// Stops the process, waits until its tree is gone and removes its temporary files.
    pub(super) async fn cleanup_process_and_files(&mut self) {
        if let Some(cleanup) = self.take_cleanup() {
            let _ = tokio::task::spawn_blocking(cleanup).await;
        }
    }

    /// Forgets the process and hands back the work that stops it. The work blocks for up to two seconds.
    pub(super) fn take_cleanup(&mut self) -> Option<impl FnOnce() + Send + 'static> {
        self.adopted_bridge = None;
        // Only the live observation cache is reset; a reserved transcript anchor survives.
        self.safe_rewind_anchors.clear();
        self.last_safe_rewind_anchor = None;
        let process = self.process.take();
        let mcp_config = self.mcp_config_file.take();
        if process.as_ref().is_some_and(|client| client.detached.load(Ordering::Acquire)) {
            // The running SDK still references this file. Its adopter becomes the cleanup owner.
            return None;
        }
        if let Some(client) = &process {
            client.closed.store(true, Ordering::Release);
        }
        let running = process.as_ref().map(|client| client.kills.begin());
        (process.is_some() || mcp_config.is_some()).then_some(move || {
            if let Some(client) = process {
                client.kill_blocking();
            }
            drop(running);
            if let Some(path) = mcp_config {
                let _ = std::fs::remove_file(path);
            }
        })
    }
}

impl Drop for ClaudeSessionState {
    fn drop(&mut self) {
        // Usually runs on an async worker, which must not wait for the process tree.
        if let Some(cleanup) = self.take_cleanup() {
            std::thread::spawn(cleanup);
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ClaudeRunningBatch {
    pub session_id: String,
    pub run_id: String,
    pub(super) channel: ClaudeChannel,
    pub(super) model_id: String,
    pub(super) system_layers: Vec<String>,
    pub(super) workspace_root: String,
    pub(super) thinking: ThinkingLevel,
    pub(super) selfcheck: ClaudeSelfCheckReport,
    pub(super) safe_rewind_anchors: Vec<String>,
    pub(super) last_safe_rewind_anchor: Option<String>,
    pub(super) last_assistant_uuid: Option<String>,
    pub(super) tail_guard: TailStripGuard,
    pub(super) mcp_file: Option<PathBuf>,
    pub(super) next_rpc: u64,
    pub(super) parser: ClaudeStreamParser,
    pub(super) capture_cache_baseline: bool,
    pub(super) strip_for_turn: bool,
}

/// Readiness reservation. Dropping it disconnects this brain, never kills the retained SDK.
pub struct PreparedClaudeBatch {
    pub(super) transport: SpawnedClaudeBridge,
    pub tool_cancel: CancellationToken,
}

impl ClaudeRunningBatch {
    pub fn native_session_id(&self) -> Option<&str> {
        self.parser.claude_session_id()
    }
}

#[derive(Clone)]
pub(super) struct ActiveClaudeTurnControl {
    pub(super) parked: Arc<tokio::sync::watch::Sender<Option<u64>>>,
    pub(super) run_id: String,
    pub(super) cancel_tx: mpsc::UnboundedSender<()>,
    pub(super) cancel_started: Arc<AtomicBool>,
    /// Closes when the turn task exits, after the result frame or process cleanup.
    pub(super) settled: tokio::sync::watch::Receiver<()>,
    pub(super) done: Arc<Notify>,
    pub(super) finished: Arc<AtomicBool>,
    pub(super) process: Option<Arc<BridgeProcessClient>>,
    pub(super) tool_cancel: CancellationToken,
}

pub(super) struct ChannelBackendStream {
    pub(super) rx: mpsc::UnboundedReceiver<Result<BackendEvent, ProviderError>>,
}

impl Stream for ChannelBackendStream {
    type Item = Result<BackendEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}
