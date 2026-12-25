mod control;
mod startup;
mod turn;
mod usage;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::{RequestCapabilities, ThinkingLevel};
use serde_json::json;

use super::{
    ActiveClaudeTurn, ClaudeSessionEntry, ClaudeSessionState, QuotaCache, RunningKills, SystemClaudeBridgeRunner,
    TailStripGuard,
};
use crate::{ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeChannel, ClaudeSelfCheckReport};

/// The channel that new turns use, and what is known about it.
pub(super) struct ChannelState {
    pub(super) channel: ClaudeChannel,
    capabilities: RequestCapabilities,
    /// The last self-check of a process of this channel.
    self_check: Option<ClaudeSelfCheckReport>,
}

impl ChannelState {
    /// Takes over the result of a self-check, unless another channel was selected in the meantime.
    fn publish(&mut self, checked: ClaudeChannel, report: &ClaudeSelfCheckReport) {
        if self.channel == checked {
            self.capabilities = report.capabilities.clone();
            self.self_check = Some(report.clone());
        }
    }
}

/// Official Claude subscription bridge controller.
pub struct ClaudeBridge {
    pub(super) config: ClaudeBridgeConfig,
    pub(super) runner: Arc<dyn ClaudeBridgeRunner>,
    pub(super) selected: Arc<Mutex<ChannelState>>,
    pub(super) quota: Arc<Mutex<QuotaCache>>,
    pub(super) interactive_quota: Arc<Mutex<QuotaCache>>,
    pub(super) usage_refreshing: Arc<AtomicBool>,
    pub(super) sessions: Arc<Mutex<HashMap<String, Arc<ClaudeSessionEntry>>>>,
    pub(super) active_turns: Arc<Mutex<HashMap<String, ActiveClaudeTurn>>>,
    pub(super) kills: RunningKills,
    pub(super) closing: Mutex<tokio::task::JoinSet<()>>,
    /// Per-session close tasks still stopping a keeper-owned bridge. The keeper
    /// names it session:<id>, so a fresh spawn must wait for the old one to go.
    pub(super) closing_by_session: Arc<Mutex<HashMap<String, Vec<tokio::sync::watch::Receiver<()>>>>>,
}

impl ClaudeBridge {
    pub fn new(config: ClaudeBridgeConfig) -> Self {
        Self::with_runner(config, Arc::new(SystemClaudeBridgeRunner))
    }

    pub fn with_runner(config: ClaudeBridgeConfig, runner: Arc<dyn ClaudeBridgeRunner>) -> Self {
        let mut capabilities = RequestCapabilities::claude_subscription();
        if !config.enable_thinking_tail_strip {
            capabilities.can_tail_strip_thinking = false;
            capabilities.thinking_counts_in_later_input = true;
        }
        let selected = ChannelState { channel: ClaudeChannel::default(), capabilities, self_check: None };
        Self {
            config,
            runner,
            selected: Arc::new(Mutex::new(selected)),
            quota: Arc::default(),
            interactive_quota: Arc::default(),
            usage_refreshing: Arc::new(AtomicBool::new(false)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            kills: RunningKills::default(),
            closing: Mutex::new(tokio::task::JoinSet::new()),
            closing_by_session: Arc::default(),
        }
    }

    pub fn config(&self) -> &ClaudeBridgeConfig {
        &self.config
    }

    pub fn capabilities(&self) -> RequestCapabilities {
        self.selected.lock().expect("channel state").capabilities.clone()
    }

    /// Effective request capabilities for one session, overlaid on the startup self-check.
    pub fn session_capabilities(&self, session_id: &str) -> RequestCapabilities {
        let caps = self.capabilities();
        let sessions = self.sessions.lock().expect("sessions");
        match sessions.get(session_id) {
            Some(entry) => entry.apply_capabilities(caps),
            None => caps,
        }
    }

    pub fn channel(&self) -> ClaudeChannel {
        self.selected.lock().expect("channel state").channel
    }

    pub fn set_channel(&self, next: ClaudeChannel) {
        let mut selected = self.selected.lock().expect("channel state");
        if selected.channel == next {
            return;
        }
        let mut capabilities = RequestCapabilities::claude_subscription();
        if next == ClaudeChannel::InteractiveCli {
            capabilities.supports_vision = false;
        }
        capabilities.rewind_available = false;
        capabilities.can_tail_strip_thinking = false;
        *selected = ChannelState { channel: next, capabilities, self_check: None };
    }

    pub fn claude_session_id(&self, session_id: &str) -> Option<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()?
        };
        entry.state.try_lock().ok().and_then(|g| g.claude_session_id.clone())
    }

    pub fn session_safe_rewind_anchor(&self, session_id: &str) -> Option<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()?
        };
        entry
            .state
            .try_lock()
            .ok()
            .filter(|g| g.process.as_ref().is_some_and(|p| !p.is_closed()))
            .and_then(|g| g.last_safe_rewind_anchor.clone())
    }

    pub fn session_observed_anchors(&self, session_id: &str) -> Vec<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()
        };
        let Some(entry) = entry else {
            return Vec::new();
        };
        entry
            .state
            .try_lock()
            .ok()
            .filter(|g| g.process.as_ref().is_some_and(|p| !p.is_closed()))
            .map(|g| g.safe_rewind_anchors.clone())
            .unwrap_or_default()
    }

    pub(super) fn ensure_session_entry(
        &self,
        session_id: &str,
        model_id: &str,
        workspace_root: &str,
        system_layers: &[String],
    ) -> Arc<ClaudeSessionEntry> {
        let mut map = self.sessions.lock().expect("sessions");
        let entry = map
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                Arc::new(ClaudeSessionEntry {
                    state: tokio::sync::Mutex::new(ClaudeSessionState {
                        model_id: model_id.to_owned(),
                        thinking: ThinkingLevel::Medium,
                        workspace_root: workspace_root.to_owned(),
                        system_layers: system_layers.to_vec(),
                        claude_session_id: None,
                        safe_rewind_anchors: Vec::new(),
                        last_safe_rewind_anchor: None,
                        last_assistant_uuid: None,
                        start_gate: Arc::new(tokio::sync::Mutex::new(())),
                        startup_warnings: Vec::new(),
                        process: None,
                        process_channel: ClaudeChannel::default(),
                        adopted_bridge: None,
                        process_self_check: None,
                        mcp_config_file: None,
                    }),
                    tail_strip_guard: Mutex::new(TailStripGuard::default()),
                    cache_baseline: Mutex::new(None),
                })
            })
            .clone();
        if let Ok(mut g) = entry.state.try_lock() {
            let gate = g.start_gate.clone();
            let Ok(_idle) = gate.try_lock() else {
                return entry.clone();
            };
            if !model_id.is_empty() {
                g.model_id = model_id.to_owned();
            }
            if !workspace_root.is_empty() {
                g.workspace_root = workspace_root.to_owned();
            }
            if !system_layers.is_empty() {
                g.system_layers = system_layers.to_vec();
            }
        }
        entry
    }

    /// On service exit: closes every bridge process within `timeout`, then kills what is left.
    pub async fn shutdown(&self, timeout: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        let (mut closing, entries) = {
            // Snapshot both sets under the same lock as close_session.
            let mut closing = self.closing.lock().expect("closing sessions");
            let sids: Vec<_> = self.sessions.lock().expect("sessions").keys().cloned().collect();
            for sid in &sids {
                self.signal_session_cancel(sid);
            }
            let mut map = self.sessions.lock().expect("sessions");
            let entries: Vec<_> = sids.iter().filter_map(|sid| map.remove(sid)).collect();
            (std::mem::take(&mut *closing), entries)
        };
        let count = entries.len();
        let rpc_timeout = self.config.shutdown_timeout;
        let mut clients = Vec::new();
        let graceful = async {
            for entry in &entries {
                let mut g = entry.state.lock().await;
                if let Some(p) = g.process.take() {
                    clients.push(p);
                }
                g.cleanup_process_and_files().await;
            }
            for client in &clients {
                let _ = client.call_rpc("shutdown", json!({ "reason": "service_shutdown" }), rpc_timeout).await;
            }
        };
        let _ = tokio::time::timeout_at(deadline, graceful).await;
        // Killed in either case, and awaited: the service exits right after this.
        for client in &clients {
            client.kill().await;
        }
        // A prior close_session may have removed a still-running child from sessions.
        if tokio::time::timeout_at(deadline, async { while closing.join_next().await.is_some() {} }).await.is_err() {
            // A cancelled turn can still own its closed session entry. Force-reap
            // its child even if aborting the close task does not drop that entry.
            let clients: Vec<_> = self
                .active_turns
                .lock()
                .expect("active_turns")
                .values()
                .map(|turn| Arc::clone(&turn.process))
                .collect();
            for client in clients {
                client.kill().await;
            }
            closing.shutdown().await;
        }
        // Dropped turns and sessions, and the tasks aborted above, leave their kills to other threads.
        self.kills.finished().await;
        count
    }

    /// Close session process and clean up temp files.
    pub fn close_session(&self, session_id: &str) {
        let mut closing = self.closing.lock().expect("closing sessions");
        while closing.try_join_next().is_some() {}
        self.signal_session_cancel(session_id);
        let removed = self.sessions.lock().expect("sessions").remove(session_id);
        if let Some(entry) = removed {
            let shutdown_timeout = self.config.shutdown_timeout;
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                // Dropping the sender (completion or abort) wakes a waiting respawn.
                let (closed_tx, closed_rx) = tokio::sync::watch::channel(());
                {
                    let mut pending = self.closing_by_session.lock().expect("closing by session");
                    pending.retain(|_, rxs| {
                        rxs.retain(|rx| rx.has_changed().is_ok());
                        !rxs.is_empty()
                    });
                    pending.entry(session_id.to_owned()).or_default().push(closed_rx);
                }
                closing.spawn_on(
                    async move {
                        let _closed = closed_tx;
                        let mut g = entry.state.lock().await;
                        if let Some(proc_client) = g.process.as_ref() {
                            let _ = proc_client
                                .call_rpc("shutdown", json!({ "reason": "session_closed" }), shutdown_timeout)
                                .await;
                        }
                        g.cleanup_process_and_files().await;
                    },
                    &rt,
                );
            } else if let Some(cleanup) = entry.state.try_lock().ok().and_then(|mut g| g.take_cleanup()) {
                cleanup();
            }
        }
    }
}
