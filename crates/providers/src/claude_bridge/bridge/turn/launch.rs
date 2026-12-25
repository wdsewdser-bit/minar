//! The start of a turn: the end of the previous one, the process of the session, and the request itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_types::ProviderError;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::super::super::{
    build_mcp_bundle, resolve_claude_transcript_path, resolve_node_bin, self_check_from_init, AdoptedBridge,
    BridgeOutputFrame, BridgeProcessClient, ClaudeRunningBatch, ClaudeSessionState, SpawnedClaudeBridge,
    StartingClaudeTurn,
};
use super::TurnStart;
use crate::{ClaudeChannel, ClaudeSelfCheckReport, ClaudeSelfCheckWarning, ClaudeStreamParser};

/// A turn that the bridge works on, until its own task takes over.
pub(super) struct StartedTurn {
    pub(super) client: Arc<BridgeProcessClient>,
    pub(super) channel_owner: u64,
    pub(super) frames: mpsc::UnboundedReceiver<BridgeOutputFrame>,
    pub(super) parser: ClaudeStreamParser,
    pub(super) warnings: Vec<ClaudeSelfCheckWarning>,
    pub(super) workspace_root: String,
    /// Kills the process if nobody takes over.
    pub(super) unfollowed: Option<StartingClaudeTurn>,
}

impl TurnStart {
    /// Takes over a turn that has been running since before this server started.
    pub(super) async fn adopt(&self, batch: ClaudeRunningBatch, transport: SpawnedClaudeBridge) -> StartedTurn {
        self.announce_tool_cancel();
        // The receiver is there before anything reads even the first byte.
        let (sender, frames) = mpsc::unbounded_channel();
        let channel_owner = batch.next_rpc;
        let client = BridgeProcessClient::start_with_channel(
            transport,
            Arc::clone(&self.quota),
            self.kills.clone(),
            Some((channel_owner, sender)),
            channel_owner + 1,
        );
        self.turn.publish(&batch.self_check);
        *self.turn.entry.tail_strip_guard.lock().expect("tail_strip_guard") = batch.tail_guard;
        let mut state = self.turn.entry.state.lock().await;
        state.thinking = batch.thinking;
        state.process_channel = batch.channel;
        state.process_self_check = Some(batch.self_check);
        state.last_assistant_uuid = batch.last_assistant_uuid;
        state.safe_rewind_anchors = batch.safe_rewind_anchors;
        state.last_safe_rewind_anchor = batch.last_safe_rewind_anchor;
        self.turn.entry.set_native_id(batch.parser.claude_session_id.clone());
        state.process = Some(Arc::clone(&client));
        state.adopted_bridge = Some(AdoptedBridge::default());
        state.mcp_config_file = batch.mcp_file;
        StartedTurn {
            client,
            channel_owner,
            frames,
            parser: batch.parser,
            warnings: Vec::new(),
            workspace_root: batch.workspace_root,
            unfollowed: None,
        }
    }

    /// Sends the turn to the process of its session, which is started first if there is none.
    pub(super) async fn launch(&self) -> Result<StartedTurn, ProviderError> {
        self.end_previous_turn().await?;
        let (turn, options) = (&self.turn, &self.request.options);
        let mut state = turn.entry.state.lock().await;
        *turn.entry.cache_baseline.lock().expect("cache baseline") = None;
        self.update_session(&mut state)?;
        self.check_channel(&state)?;
        let has_process = self.keep_process(&mut state).await;
        let mcp_env = options.mcp_env.as_ref();
        let mcp = build_mcp_bundle(&turn.session_id, &turn.config, mcp_env, &mut state.mcp_config_file)?;
        if !has_process {
            let cwd = PathBuf::from(&state.workspace_root);
            let params = self.process_params(&state, mcp.as_ref());
            drop(state);
            let (client, report) = self.start_process(&cwd, params).await?;
            state = turn.entry.state.lock().await;
            self.install_process(&mut state, client, report).await?;
        }
        let client = state.process.clone().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge process unavailable".to_owned(),
            retryable: false,
        })?;
        let check = state.process_self_check.as_ref().expect("live Claude self-check");
        if options.resume_session_at.is_some() && !check.capabilities.rewind_available {
            let reason = check.error.as_deref().unwrap_or("rewind_available=false (degraded to window-handoff only)");
            return Err(ProviderError::CapabilityUnsupported { capability: format!("rewind_to: {reason}") });
        }

        let params = self.turn_params(&state, mcp.as_ref());
        self.announce_tool_cancel();
        let (channel_owner, frames) = client.install_turn_channel()?;
        let unfollowed = StartingClaudeTurn {
            client: Arc::clone(&client),
            channel_owner,
            tool_cancel: turn.tool_cancel.clone(),
            armed: true,
        };
        drop(state);
        let op = if options.resume_session_at.is_some() { "rewind" } else { "send_turn" };
        let accepted = client.call_rpc(op, params, turn.config.rpc_timeout).await;
        let mut state = turn.entry.state.lock().await;
        if let Err(error) = accepted {
            client.clear_turn_channel(channel_owner);
            state.cleanup_process_and_files().await;
            return Err(error);
        }
        Ok(StartedTurn {
            client,
            channel_owner,
            frames,
            parser: ClaudeStreamParser::new().with_defer_finished(true),
            warnings: std::mem::take(&mut state.startup_warnings),
            workspace_root: state.workspace_root.clone(),
            unfollowed: Some(unfollowed),
        })
    }

    fn announce_tool_cancel(&self) {
        if let Some(announce) = self.request.options.mcp_env.as_ref().and_then(|mcp| mcp.on_turn_tool_cancel.as_ref()) {
            announce(self.turn.tool_cancel.clone());
        }
    }

    /// Two queries of one session must never run at once: the old one could still emit events.
    async fn end_previous_turn(&self) -> Result<(), ProviderError> {
        let turn = &self.turn;
        let previous = turn.active_turns.lock().expect("active_turns").get(&turn.session_id).cloned();
        let Some(previous) = previous else { return Ok(()) };
        let limit = turn.config.shutdown_timeout + Duration::from_secs(2);
        if previous.control.supersede(limit).await {
            return Ok(());
        }
        previous.tool_cancel.cancel();
        previous.process.kill().await;
        previous.control.stop();
        if previous.control.over_within(turn.config.rpc_timeout + limit).await {
            return Ok(());
        }
        Err(ProviderError::Transport {
            message: "old Claude turn did not finish cleanup after termination; refusing channel handoff".to_owned(),
            retryable: true,
        })
    }

    /// Takes over what the request says about the session. A stored native id only counts while none is in memory.
    fn update_session(&self, state: &mut ClaudeSessionState) -> Result<(), ProviderError> {
        let request = &self.request;
        state.thinking = request.options.thinking;
        if !request.model_id.is_empty() {
            state.model_id.clone_from(&request.model_id);
        }
        if !request.workspace_root.is_empty() {
            state.workspace_root.clone_from(&request.workspace_root);
        }
        if !request.system_layers.is_empty() {
            state.system_layers.clone_from(&request.system_layers);
        }
        let Some(stored) = request.options.restore_session_id.as_deref().map(str::trim) else { return Ok(()) };
        match self.turn.entry.native_id().as_deref() {
            None if !stored.is_empty() => self.turn.entry.set_native_id(Some(stored.to_owned())),
            Some(native) if native != stored && request.options.resume_session_at.is_some() => {
                return Err(ProviderError::Protocol {
                    message: "UNSAFE_REWIND_ANCHOR: the native Claude session changed before rewind".to_owned(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Refuses what the channel cannot do, and a conversation that lives in the profile of another channel.
    fn check_channel(&self, state: &ClaudeSessionState) -> Result<(), ProviderError> {
        let options = &self.request.options;
        let interactive = self.turn.channel == ClaudeChannel::InteractiveCli;
        let unsupported = |reason: &str| Err(ProviderError::CapabilityUnsupported { capability: reason.to_owned() });
        if interactive && (!options.image_content.is_empty() || options.resume_session_at.is_some()) {
            return unsupported("Interactive Claude CLI does not support images or rewind; select an SDK channel");
        }
        let Some(native) = self.turn.entry.native_id() else { return Ok(()) };
        let started_in_other = state.process_self_check.is_some()
            && (state.process_channel == ClaudeChannel::InteractiveCli) != interactive;
        if started_in_other || (!interactive && has_interactive_transcript(&native, &state.workspace_root)) {
            return unsupported("This native conversation belongs to another Claude profile; go back to the earlier channel or start a new session");
        }
        Ok(())
    }

    /// Whether the session has a process that this turn can use. Any other one is stopped.
    async fn keep_process(&self, state: &mut ClaudeSessionState) -> bool {
        let usable = |state: &ClaudeSessionState| {
            state.process_channel == self.turn.channel
                && state.process.as_ref().is_some_and(|client| !client.is_closed())
        };
        let mut anchors = None;
        if usable(state) {
            // A rewind still needs the anchors and diagnostics of the adopted bridge for this turn.
            let replace = self.request.options.resume_session_at.is_none() && self.adopted_bridge_is_idle(state).await;
            if replace {
                anchors = Some((std::mem::take(&mut state.safe_rewind_anchors), state.last_safe_rewind_anchor.take()));
            } else if usable(state) {
                return true;
            }
        }
        state.cleanup_process_and_files().await;
        if let Some((observed, last)) = anchors {
            state.safe_rewind_anchors = observed;
            state.last_safe_rewind_anchor = last;
        }
        false
    }

    /// Whether the process came from the previous server and can be replaced now. The start gate keeps
    /// other turns and the keep-alive out meanwhile.
    async fn adopted_bridge_is_idle(&self, state: &ClaudeSessionState) -> bool {
        let (Some(adopted), Some(client), Some(native)) =
            (&state.adopted_bridge, &state.process, self.turn.entry.native_id())
        else {
            return false;
        };
        let has_pending_rpcs = || !client.pending_rpcs.lock().expect("pending RPCs").is_empty();
        if has_pending_rpcs() {
            return false;
        }
        let Ok(status) = client.call_rpc("status", json!({}), self.turn.config.rpc_timeout).await else { return false };
        if status["session_id"].as_str() != Some(native.as_str()) {
            return false;
        }
        let ready = match status["hot_replace_ready"].as_bool() {
            Some(ready) => ready,
            None => adopted.legacy_ready(&status) && legacy_drain_is_over(&status).await,
        };
        ready && !has_pending_rpcs()
    }

    /// Starts the process of the session and checks it.
    async fn start_process(
        &self,
        cwd: &Path,
        params: Value,
    ) -> Result<(Arc<BridgeProcessClient>, ClaudeSelfCheckReport), ProviderError> {
        let turn = &self.turn;
        let degraded = |reason: String, error: ProviderError| {
            turn.publish(&ClaudeSelfCheckReport::degraded(reason));
            error
        };
        let script = turn.config.bridge_script.as_deref().ok_or_else(|| {
            let message = "claude-bridge script (bridge/claude/main.mjs) not found".to_owned();
            degraded(message.clone(), ProviderError::Protocol { message })
        })?;
        // A handoff or model switch closes the old conversation in the background;
        // its keeper bridge must be stopped before the same id is spawned again.
        let closing =
            self.closing_by_session.lock().expect("closing by session").remove(&turn.session_id).unwrap_or_default();
        for mut closed in closing {
            let _ =
                tokio::time::timeout(turn.config.shutdown_timeout + Duration::from_secs(10), closed.changed()).await;
        }
        let node = resolve_node_bin(turn.config.node_bin.as_deref());
        let spawned = turn
            .runner
            .spawn_session(&turn.session_id, &node, script, cwd, &self.env)
            .map_err(|error| degraded(error.to_string(), error))?;
        let client = BridgeProcessClient::start(spawned, Arc::clone(&self.quota), self.kills.clone());
        let result = match client.call_rpc("initialize", params, turn.config.init_timeout).await {
            Ok(result) => result,
            Err(error) => {
                client.kill().await;
                return Err(degraded(format!("claude-bridge initialize failed: {error}"), error));
            }
        };
        let report = self_check_from_init(&result, turn.config.enable_thinking_tail_strip);
        turn.publish(&report);
        Ok((client, report))
    }

    /// Gives the new process to the session, unless the turn was cancelled or the session closed meanwhile.
    async fn install_process(
        &self,
        state: &mut ClaudeSessionState,
        client: Arc<BridgeProcessClient>,
        report: ClaudeSelfCheckReport,
    ) -> Result<(), ProviderError> {
        let turn = &self.turn;
        let current = self.sessions.lock().expect("sessions").get(&turn.session_id).cloned();
        if turn.cancel.is_cancelled() || !current.is_some_and(|entry| Arc::ptr_eq(&entry, &turn.entry)) {
            client.kill().await;
            return Err(ProviderError::Cancelled);
        }
        if !report.available {
            client.kill().await;
            let reason = report.error.as_deref().unwrap_or("Claude bridge transport unavailable");
            return Err(ProviderError::CapabilityUnsupported { capability: format!("claude_bridge: {reason}") });
        }
        state.startup_warnings.clone_from(&report.warnings);
        state.process = Some(client);
        state.process_channel = turn.channel;
        state.process_self_check = Some(report);
        Ok(())
    }
}

/// Whether the interactive CLI keeps this conversation in its own profile.
fn has_interactive_transcript(native: &str, workspace_root: &str) -> bool {
    harness_process::user_home()
        .and_then(|home| {
            let profile = home.join(".harness").join("claude-cli");
            resolve_claude_transcript_path(native, Path::new(workspace_root), Some(&profile))
        })
        .is_some_and(|path| path.is_file())
}

/// Bridges of protocol 6 close their detached SDK and quota drain within 1.5 s of the result. They publish the
/// summary after the drain was started.
async fn legacy_drain_is_over(status: &Value) -> bool {
    let Some(at) = status["last_turn_summary"]["at_ms"].as_u64() else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let elapsed = now.saturating_sub(Duration::from_millis(at));
    tokio::time::sleep(Duration::from_millis(1500).saturating_sub(elapsed)).await;
    true
}
