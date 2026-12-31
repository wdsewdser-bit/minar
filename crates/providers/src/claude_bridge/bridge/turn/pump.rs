//! The task of a running turn: passes the frames of the bridge on until the turn ends.

use std::ops::ControlFlow::{self, Break, Continue};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use harness_types::{BackendEvent, ModelEvent, NativeItem, ProviderError};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::DropGuard;

use super::super::super::{
    resolve_claude_transcript_path, ActiveClaudeTurn, BridgeOutputFrame, BridgeProcessClient, ClaudeCacheBaseline,
    ClaudeRunningBatch,
};
use super::launch::StartedTurn;
use super::Turn;
use crate::bridge_turn::{TurnControl, TurnEvents, TurnSignals};
use crate::tool_activity::ToolActivity;
use crate::{BackendStream, ClaudeChannel, ClaudeStreamParser};

/// How a turn left the bridge.
#[derive(PartialEq)]
enum End {
    /// Ready for the next turn.
    Idle,
    /// In an unknown state. Its process is killed.
    Broken,
}

impl StartedTurn {
    /// Passes the events of the turn on in a task of its own, which ends with the turn.
    pub(super) fn follow(self, turn: Turn, activity: ToolActivity, tools: DropGuard) -> BackendStream {
        let (events, stream) = TurnEvents::channel();
        for warning in self.warnings {
            events.warn(format!("[{}] {}", warning.code, warning.message));
        }
        let (control, signals) = TurnControl::new(&turn.run_id);
        let parked = Arc::new(watch::channel(None).0);
        let active = ActiveClaudeTurn {
            control,
            can_park: turn.channel != ClaudeChannel::InteractiveCli,
            parked: Arc::clone(&parked),
            process: Arc::clone(&self.client),
            tool_cancel: turn.tool_cancel.clone(),
        };
        turn.active_turns.lock().expect("active_turns").insert(turn.session_id.clone(), active);
        let pump = TurnPump {
            deadline: Instant::now() + turn.config.turn_timeout,
            turn,
            client: self.client,
            channel_owner: self.channel_owner,
            frames: self.frames,
            workspace_root: self.workspace_root,
            parked,
            activity,
            signals,
            events,
            _tools: tools,
            parser: self.parser,
            cancelled: false,
            faulted: false,
            completed: false,
            cache_baseline_available: false,
        };
        tokio::spawn(pump.run());
        // Nothing is awaited since the spawn, so the turn always has exactly one owner.
        if let Some(mut unfollowed) = self.unfollowed {
            unfollowed.armed = false;
        }
        stream
    }
}

struct TurnPump {
    turn: Turn,
    client: Arc<BridgeProcessClient>,
    channel_owner: u64,
    frames: mpsc::UnboundedReceiver<BridgeOutputFrame>,
    workspace_root: String,
    parked: Arc<watch::Sender<Option<u64>>>,
    activity: ToolActivity,
    // Before the events: whoever sees the end of the stream also sees that the turn is over.
    signals: TurnSignals,
    events: TurnEvents,
    _tools: DropGuard,
    parser: ClaudeStreamParser,
    deadline: Instant,
    cancelled: bool,
    /// The bridge reached a state it cannot leave. The error that says why follows.
    faulted: bool,
    /// `turn_completed` has arrived, so the turn can no longer change hands.
    completed: bool,
    cache_baseline_available: bool,
}

impl TurnPump {
    async fn run(mut self) {
        let end = loop {
            if let Break(end) = self.step().await {
                break end;
            }
        };
        self.turn.tool_cancel.cancel();
        if end == End::Broken || self.client.is_closed() {
            self.client.kill().await;
            let mut state = self.turn.entry.state.lock().await;
            if state.process.as_ref().is_some_and(|process| Arc::ptr_eq(process, &self.client)) {
                state.cleanup_process_and_files().await;
            }
        }
    }

    async fn step(&mut self) -> ControlFlow<End> {
        match self.next_frame().await? {
            BridgeOutputFrame::Event(frame) => self.on_event(&frame).await,
            BridgeOutputFrame::StdoutClosed(detail) => {
                if self.cancelled {
                    self.events.fail(ProviderError::Cancelled);
                } else {
                    self.events.send_all(self.parser.finish_on_eof(detail.as_deref()));
                }
                Break(End::Broken)
            }
        }
    }

    /// The next frame of the bridge, unless the turn is killed first or silent for too long.
    async fn next_frame(&mut self) -> ControlFlow<End, BridgeOutputFrame> {
        loop {
            let turn_timeout = self.turn.config.turn_timeout;
            let (deadline, ending) = (self.deadline, self.cancelled || self.faulted);
            let silence = async {
                if ending {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    self.activity.idle_until(deadline, turn_timeout).await;
                }
            };
            tokio::select! {
                biased;
                _ = self.turn.cancel.cancelled(), if !self.cancelled => self.interrupt("cancellation_token"),
                _ = self.signals.stop_requested() => {
                    if self.cancelled {
                        self.kill().await;
                        self.events.fail(ProviderError::Cancelled);
                        return Break(End::Broken);
                    }
                    self.interrupt("signal_cancel");
                }
                _ = silence => {
                    self.kill().await;
                    self.events.fail(self.silence_error());
                    return Break(End::Broken);
                }
                frame = self.frames.recv() => {
                    // The limit is for silence: frames move it, so a long task with many steps is not cut off.
                    if frame.is_some() && !ending {
                        self.deadline = Instant::now() + turn_timeout;
                    }
                    return Continue(frame.unwrap_or(BridgeOutputFrame::StdoutClosed(None)));
                }
            }
        }
    }

    /// The first cancel: the bridge gets a short time to end the turn in order.
    fn interrupt(&mut self, reason: &'static str) {
        self.cancelled = true;
        self.signals.mark_stopping();
        let limit = self.turn.config.shutdown_timeout + Duration::from_secs(2);
        self.deadline = self.deadline.min(Instant::now() + limit);
        self.client.interrupt(reason, self.turn.config.rpc_timeout);
    }

    async fn kill(&self) {
        self.turn.tool_cancel.cancel();
        self.client.kill().await;
    }

    fn silence_error(&self) -> ProviderError {
        if self.cancelled {
            return ProviderError::Cancelled;
        }
        let message = if self.faulted {
            "claude-bridge entered terminal fault state without a fatal error diagnostic".to_owned()
        } else {
            format!("claude-bridge turn timed out after {:?}", self.turn.config.turn_timeout)
        };
        ProviderError::Transport { message, retryable: true }
    }

    async fn on_event(&mut self, frame: &Value) -> ControlFlow<End> {
        let (name, data) = (frame["event"].as_str().unwrap_or(""), &frame["data"]);
        match name {
            "hot_parked" => {
                self.parked.send_replace(data["deploy_id"].as_u64());
                return Continue(());
            }
            "hot_fence" => {
                if let Some(deploy_id) = data["deploy_id"].as_u64() {
                    self.on_hot_fence(deploy_id).await;
                }
                return Continue(());
            }
            "turn_completed" => {
                self.completed = true;
                self.cache_baseline_available = data["cache_baseline_available"] == true;
            }
            _ => {}
        }
        let events = self.parser.feed_value(frame);
        self.update_session(name, frame).await;
        let failed = events.iter().any(Result::is_err);
        self.events.send_all(events);
        if failed {
            if self.cancelled {
                self.events.fail(ProviderError::Cancelled);
            }
            return Break(End::Broken);
        }
        match data["to"].as_str().filter(|_| name == "state_changed") {
            Some("Idle") if !self.faulted => return Break(self.finish_on_idle().await),
            Some("Failed" | "Uncertain" | "Closed") => {
                // The error follows this event. The process takes no new turn from now on.
                self.faulted = true;
                self.client.closed.store(true, Ordering::Release);
                self.deadline = self.deadline.min(Instant::now() + self.turn.config.rpc_timeout);
            }
            _ => {}
        }
        Continue(())
    }

    /// Everything after this event goes to the next server. It gets the turn as it is now, unless a half
    /// terminal, a pending RPC or a rewind would cross the cut.
    async fn on_hot_fence(&self, deploy_id: u64) {
        let state = self.turn.entry.state.lock().await;
        if *self.parked.borrow() != Some(deploy_id)
            || self.cancelled
            || self.faulted
            || self.completed
            || self.parser.has_finished()
            || self.parser.pending_finished.is_some()
            || self.parser.claude_session_id.is_none()
            || !self.client.pending_rpcs.lock().expect("pending RPCs").is_empty()
        {
            return;
        }
        let batch = ClaudeRunningBatch {
            session_id: self.turn.session_id.clone(),
            run_id: self.turn.run_id.clone(),
            channel: self.turn.channel,
            model_id: state.model_id.clone(),
            workspace_root: state.workspace_root.clone(),
            thinking: state.thinking,
            system_layers: state.system_layers.clone(),
            safe_rewind_anchors: state.safe_rewind_anchors.clone(),
            last_safe_rewind_anchor: state.last_safe_rewind_anchor.clone(),
            last_assistant_uuid: state.last_assistant_uuid.clone(),
            self_check: state.process_self_check.clone().expect("initialized active bridge"),
            mcp_file: state.mcp_config_file.clone(),
            parser: self.parser.clone(),
            tail_guard: *self.turn.entry.tail_strip_guard.lock().expect("tail_strip_guard"),
            next_rpc: self.client.req_seq.load(Ordering::Relaxed),
            capture_cache_baseline: self.turn.capture_cache_baseline,
            strip_for_turn: self.turn.strip_tail,
        };
        self.events.send(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
            item: NativeItem {
                backend: "claude-bridge".into(),
                kind: "keeper_fence".into(),
                payload: json!({"deploy_id":deploy_id,"provider":batch}),
            },
        })));
    }

    /// Keeps what the frame said about the session for the turns after this one.
    async fn update_session(&mut self, name: &str, frame: &Value) {
        let parser = &mut self.parser;
        // A piece of text changes nothing here, and there are thousands of them.
        if !parser.take_session_change() && frame["data"]["type"] == "stream_event" {
            return;
        }
        if let Some(guard) = parser.tail_strip_guard {
            *self.turn.entry.tail_strip_guard.lock().expect("tail_strip_guard") = guard;
        }
        let mut state = self.turn.entry.state.lock().await;
        if let Some(adopted) = state.adopted_bridge.as_mut() {
            adopted.observe(frame);
        }
        if name == "window_handoff" {
            state.last_assistant_uuid = None;
            state.last_safe_rewind_anchor = None;
            state.safe_rewind_anchors.clear();
        }
        if let Some(native) = parser.claude_session_id() {
            self.turn.entry.set_native_id(Some(native.to_owned()));
        }
        if let Some(uuid) = parser.last_assistant_uuid() {
            state.last_assistant_uuid = Some(uuid.to_owned());
        }
        if let Some(anchor) = parser.safe_rewind_anchor() {
            state.last_safe_rewind_anchor = Some(anchor.to_owned());
        }
        for anchor in parser.take_new_anchors() {
            if !state.safe_rewind_anchors.contains(anchor) {
                state.safe_rewind_anchors.push(anchor.clone());
            }
        }
    }

    /// The bridge has nothing left to do: strips the tail, keeps the cache baseline and hands out the result.
    async fn finish_on_idle(&mut self) -> End {
        if !self.cancelled {
            self.strip_tail().await;
        }
        // Node queues strip diagnostics before its RPC response. Deliver them before Finished.
        while let Ok(frame) = self.frames.try_recv() {
            if let BridgeOutputFrame::Event(frame) = frame {
                self.events.send_all(self.parser.feed_value(&frame));
            }
        }
        if self.cancelled {
            self.events.fail(ProviderError::Cancelled);
            return End::Idle;
        }
        if self.cache_baseline_available && self.turn.capture_cache_baseline {
            self.keep_cache_baseline().await;
        }
        if let Some(finished) = self.parser.flush_on_idle() {
            let end = if finished.is_ok() { End::Idle } else { End::Broken };
            self.events.send(finished);
            return end;
        }
        if self.parser.has_finished() {
            return End::Idle;
        }
        // Idle without result/turn_completed must fail explicitly, never end as a silent empty turn.
        self.events.fail(ProviderError::Transport {
            message: "claude-bridge reached Idle without a result/turn_completed (refusing silent truncation)"
                .to_owned(),
            retryable: true,
        });
        End::Broken
    }

    fn transcript(&self) -> Option<PathBuf> {
        let profile = self.turn.config.effective_claude_config_dir();
        resolve_claude_transcript_path(self.parser.claude_session_id()?, Path::new(&self.workspace_root), profile)
    }

    async fn strip_tail(&self) {
        let (turn, config) = (&self.turn, &self.turn.config);
        let at_boundary = matches!(&self.parser.pending_finished, Some(ModelEvent::Finished { native_finish_reason: Some(reason), .. }) if reason == "harness_batch_boundary_end");
        let capabilities = turn.selected.lock().expect("channel state").capabilities.clone();
        if !(turn.strip_tail && config.enable_thinking_tail_strip && config.auto_strip_tail_on_idle)
            || turn.channel == ClaudeChannel::InteractiveCli
            || at_boundary
            || !turn.entry.apply_capabilities(capabilities).can_tail_strip_thinking
        {
            return;
        }
        let protected = {
            let state = turn.entry.state.lock().await;
            // A bridge that is about to be replaced must not start another comparison of its own.
            if state.adopted_bridge.is_some() {
                return;
            }
            turn.runner.supports_hot_attach().then(|| state.safe_rewind_anchors.clone())
        };
        let Some(path) = self.transcript().filter(|path| path.is_file()) else { return };
        let mut params = json!({"transcript_path": path.to_string_lossy(), "dry_run": false, "drain_timeout_ms": 2500});
        if let Some(anchors) = protected {
            params["protected_uuids"] = json!(anchors);
        }
        match self.client.call_rpc("strip_tail", params, config.rpc_timeout).await {
            Ok(result) if result["changed"] == false && result["reason"] == "quota_query_draining" => {
                self.events.warn("[TAIL_STRIP_SKIPPED] quota_query_draining");
            }
            Ok(_) => {}
            Err(error) => self.events.warn(format!("[TAIL_STRIP_SKIPPED] {error}")),
        }
    }

    async fn keep_cache_baseline(&self) {
        let (Some(native), Some(path)) = (self.parser.claude_session_id(), self.transcript()) else { return };
        let params = json!({"transcript_path":path});
        match self.client.call_rpc("cache_baseline", params, self.turn.config.rpc_timeout).await {
            Ok(value) => {
                if let Ok(recipe) = serde_json::from_value(value) {
                    let (native_id, channel) = (native.to_owned(), self.turn.channel);
                    *self.turn.entry.cache_baseline.lock().expect("cache baseline") =
                        Some(ClaudeCacheBaseline { native_id, channel, recipe });
                }
            }
            // Without this the baseline is silently never stored, and the keep-alive does not survive a restart.
            Err(error) => eprintln!("claude cache baseline {native}: {error}"),
        }
    }
}

/// Leaves the session ready for its next turn. Runs before the signals say that this one is over.
impl Drop for TurnPump {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Nobody follows the process any more. The next turn starts a new one.
            self.turn.tool_cancel.cancel();
            self.client.kill_detached();
        }
        self.client.clear_turn_channel(self.channel_owner);
        // A second panic would end the whole program.
        let mut turns = self.turn.active_turns.lock().unwrap_or_else(PoisonError::into_inner);
        if turns.get(&self.turn.session_id).is_some_and(|active| active.control.run_id() == self.turn.run_id) {
            turns.remove(&self.turn.session_id);
        }
    }
}
