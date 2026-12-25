//! One turn from its start to its last event.

mod launch;
mod params;
mod pump;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use harness_types::{ProviderError, ThinkingLevel};
use tokio_util::sync::CancellationToken;

use super::super::{
    ActiveClaudeTurn, ClaudeRunningBatch, ClaudeSessionEntry, PreparedClaudeBatch, QuotaCache, RunningKills,
    SpawnedClaudeBridge,
};
use super::{ChannelState, ClaudeBridge};
use crate::{
    BackendStream, BoxFuture, ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeChannel, ClaudeMcpSessionEnv,
    ClaudeSelfCheckReport, ClaudeTurnOptions,
};

pub(super) use params::initialize_params;

/// A turn and what it needs from the bridge until its last event.
struct Turn {
    session_id: String,
    run_id: String,
    channel: ClaudeChannel,
    strip_tail: bool,
    capture_cache_baseline: bool,
    cancel: CancellationToken,
    /// Stops the tools that run on the host for this turn.
    tool_cancel: CancellationToken,
    config: ClaudeBridgeConfig,
    runner: Arc<dyn ClaudeBridgeRunner>,
    selected: Arc<Mutex<ChannelState>>,
    active_turns: Arc<Mutex<HashMap<String, ActiveClaudeTurn>>>,
    entry: Arc<ClaudeSessionEntry>,
}

impl Turn {
    fn publish(&self, report: &ClaudeSelfCheckReport) {
        self.selected.lock().expect("channel state").publish(self.channel, report);
    }
}

/// What the caller wants from the turn.
struct TurnRequest {
    model_id: String,
    workspace_root: String,
    system_layers: Vec<String>,
    user_prompt: String,
    options: ClaudeTurnOptions,
}

/// A turn that has not started yet, with what only the start needs.
struct TurnStart {
    turn: Turn,
    request: TurnRequest,
    env: Vec<(String, String)>,
    sessions: Arc<Mutex<HashMap<String, Arc<ClaudeSessionEntry>>>>,
    closing_by_session: Arc<Mutex<HashMap<String, Vec<tokio::sync::watch::Receiver<()>>>>>,
    quota: Arc<Mutex<QuotaCache>>,
    kills: RunningKills,
}

impl TurnStart {
    /// Starts the turn, or takes over the `running` one, and returns its events. One start at a time per session.
    async fn run(
        self,
        running: Option<(ClaudeRunningBatch, SpawnedClaudeBridge)>,
    ) -> Result<BackendStream, ProviderError> {
        let gate = self.turn.entry.state.lock().await.start_gate.clone();
        let _starting = gate.lock().await;
        // Stops the tools again if the start fails or is given up.
        let tools = self.turn.tool_cancel.clone().drop_guard();
        let started = match running {
            Some((batch, transport)) => self.adopt(batch, transport).await,
            None => self.launch().await?,
        };
        let activity = self.request.options.mcp_env.map(|mcp| mcp.tool_activity).unwrap_or_default();
        Ok(started.follow(self.turn, activity, tools))
    }
}

impl ClaudeBridge {
    /// Starts one turn: the process and its self-check, the MCP servers, the rewind and the tail strip when idle.
    pub fn run_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<ClaudeMcpSessionEnv>,
        thinking: ThinkingLevel,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let mut opts = ClaudeTurnOptions::with_thinking(thinking);
        opts.mcp_env = mcp_env;
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            opts,
            cancel,
        )
    }

    pub fn run_turn_with_options(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: ClaudeTurnOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let request = TurnRequest {
            model_id: model_id.into(),
            workspace_root: workspace_root.into(),
            system_layers,
            user_prompt: user_prompt.into(),
            options,
        };
        let (session_id, run_id, tool_cancel) = (session_id.into(), run_id.into(), CancellationToken::new());
        let start = self.turn_start(session_id, run_id, self.channel(), request, cancel, tool_cancel);
        Box::pin(start.run(None))
    }

    /// Reuses the running iterator and its parser. No initialize, rewind or send_turn RPC.
    pub fn attach_running_batch(
        &self,
        batch: ClaudeRunningBatch,
        prepared: PreparedClaudeBatch,
        mcp_env: ClaudeMcpSessionEnv,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let options = ClaudeTurnOptions {
            capture_cache_baseline: batch.capture_cache_baseline,
            enable_thinking_tail_strip: Some(batch.strip_for_turn),
            mcp_env: Some(mcp_env),
            ..ClaudeTurnOptions::with_thinking(batch.thinking)
        };
        let request = TurnRequest {
            model_id: batch.model_id.clone(),
            workspace_root: batch.workspace_root.clone(),
            system_layers: batch.system_layers.clone(),
            user_prompt: String::new(),
            options,
        };
        let (session_id, run_id) = (batch.session_id.clone(), batch.run_id.clone());
        let start = self.turn_start(session_id, run_id, batch.channel, request, cancel, prepared.tool_cancel);
        Box::pin(start.run(Some((batch, prepared.transport))))
    }

    fn turn_start(
        &self,
        session_id: String,
        run_id: String,
        channel: ClaudeChannel,
        request: TurnRequest,
        cancel: CancellationToken,
        tool_cancel: CancellationToken,
    ) -> TurnStart {
        let entry =
            self.ensure_session_entry(&session_id, &request.model_id, &request.workspace_root, &request.system_layers);
        TurnStart {
            turn: Turn {
                session_id,
                run_id,
                channel,
                strip_tail: request.options.enable_thinking_tail_strip.unwrap_or(true),
                capture_cache_baseline: request.options.capture_cache_baseline,
                cancel,
                tool_cancel,
                config: self.config.clone(),
                runner: Arc::clone(&self.runner),
                selected: Arc::clone(&self.selected),
                active_turns: Arc::clone(&self.active_turns),
                entry,
            },
            request,
            env: self.build_spawn_env(channel),
            sessions: Arc::clone(&self.sessions),
            closing_by_session: Arc::clone(&self.closing_by_session),
            quota: Arc::clone(self.channel_quota(channel)),
            kills: self.kills.clone(),
        }
    }
}
