//! One turn from its start to its last event.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{BackendEvent, ModelEvent, NativeItem, ProviderError, ThinkingLevel};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use super::super::{
    bridge_effort_params, build_mcp_bundle, normalize_claude_model, parse_selfcheck_from_init_result,
    resolve_claude_transcript_path, resolve_node_bin, thinking_level_to_bridge_params, ActiveClaudeTurnControl,
    AdoptedBridge, BridgeOutputFrame, BridgeProcessClient, ChannelBackendStream, ClaudeCacheBaseline,
    ClaudeRunningBatch, PreparedClaudeBatch, StartingClaudeTurn,
};
use super::ClaudeBridge;
use crate::{
    BackendStream, BoxFuture, ClaudeChannel, ClaudeMcpSessionEnv, ClaudeSelfCheckReport, ClaudeStreamParser,
    ClaudeTurnOptions,
};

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
        self.run_or_attach_batch(
            session_id.into(),
            run_id.into(),
            model_id.into(),
            workspace_root.into(),
            system_layers,
            user_prompt.into(),
            options,
            cancel,
            None,
        )
    }

    /// Reuses the running iterator and its parser. No initialize, rewind or send_turn RPC.
    pub fn attach_running_batch(
        &self,
        batch: ClaudeRunningBatch,
        prepared: PreparedClaudeBatch,
        mcp_env: ClaudeMcpSessionEnv,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let mut options = ClaudeTurnOptions::with_thinking(batch.thinking);
        options.capture_cache_baseline = batch.capture_cache_baseline;
        options.enable_thinking_tail_strip = Some(batch.strip_for_turn);
        options.mcp_env = Some(mcp_env);
        self.run_or_attach_batch(
            batch.session_id.clone(),
            batch.run_id.clone(),
            batch.model_id.clone(),
            batch.workspace_root.clone(),
            batch.system_layers.clone(),
            String::new(),
            options,
            cancel,
            Some((batch, prepared)),
        )
    }

    fn run_or_attach_batch(
        &self,
        session_id: String,
        run_id: String,
        model_id: String,
        workspace_root: String,
        system_layers: Vec<String>,
        user_prompt: String,
        options: ClaudeTurnOptions,
        cancel: CancellationToken,
        attach: Option<(ClaudeRunningBatch, PreparedClaudeBatch)>,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let sessions = Arc::clone(&self.sessions);
        let strip_for_turn = options.enable_thinking_tail_strip.unwrap_or(true);

        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let active_turns = Arc::clone(&self.active_turns);
        let session_entry = self.ensure_session_entry(&session_id, &model_id, &workspace_root, &system_layers);
        let selected = Arc::clone(&self.channel);
        let channel = attach.as_ref().map(|(b, _)| b.channel).unwrap_or_else(|| self.channel());
        let env_vars = self.build_spawn_env(channel);
        let rewind_config_dir = self.rewind_config_dir().map(Path::to_path_buf);
        let startup_selfcheck_arc = Arc::clone(&self.startup_selfcheck);
        let capabilities_arc = Arc::clone(&self.capabilities);
        let quota = Arc::clone(self.channel_quota(channel));
        let closing_by_session = Arc::clone(&self.closing_by_session);
        let kills = self.kills.clone();

        Box::pin(async move {
            let publish_check = |report: &ClaudeSelfCheckReport| {
                if *selected.lock().expect("Claude channel") == channel {
                    *capabilities_arc.lock().expect("capabilities") = report.capabilities.clone();
                    *startup_selfcheck_arc.lock().expect("startup_selfcheck") = Some(report.clone());
                }
            };
            let start_gate = session_entry.state.lock().await.start_gate.clone();
            let _start_guard = start_gate.lock().await;
            let turn_tool_cancel = attach.as_ref().map(|(_, p)| p.tool_cancel.clone()).unwrap_or_default();
            let turn_tool_guard = turn_tool_cancel.clone().drop_guard();

            let (
                client,
                channel_owner,
                mut frame_rx,
                initial_parser,
                mut starting_turn,
                startup_warnings,
                ws_root_for_strip,
            ) = if let Some((batch, prepared)) = attach {
                if let Some(cb) = options.mcp_env.as_ref().and_then(|mcp| mcp.on_turn_tool_cancel.as_ref()) {
                    cb(turn_tool_cancel.clone());
                }
                // Install the receiver before the pump reads even the first suffix byte.
                let spawned = prepared.transport;
                let (tx, rx) = mpsc::unbounded_channel();
                let owner = batch.next_rpc;
                let client = BridgeProcessClient::start_with_channel(
                    spawned,
                    quota.clone(),
                    kills,
                    Some((owner, tx)),
                    owner + 1,
                );
                let mut guard = session_entry.state.lock().await;
                guard.thinking = batch.thinking;
                guard.process_channel = batch.channel;
                guard.process_selfcheck = Some(batch.selfcheck.clone());
                publish_check(&batch.selfcheck);
                guard.last_assistant_uuid = batch.last_assistant_uuid;
                guard.safe_rewind_anchors = batch.safe_rewind_anchors;
                guard.last_safe_rewind_anchor = batch.last_safe_rewind_anchor;
                guard.claude_session_id = batch.parser.claude_session_id.clone();
                guard.process = Some(client.clone());
                guard.adopted_bridge = Some(AdoptedBridge::default());
                guard.mcp_config_file = batch.mcp_file;
                guard.emitted_startup_warnings = true;
                *session_entry.tail_strip_guard.lock().unwrap() = batch.tail_guard;
                (client, owner, rx, batch.parser, None, Vec::new(), batch.workspace_root)
            } else {
                let prev_turn = { active_turns.lock().expect("active_turns").get(&session_id).cloned() };
                if let Some(prev) = prev_turn {
                    if !prev.finished.load(Ordering::Acquire) {
                        if !prev.cancel_started.swap(true, Ordering::AcqRel) {
                            let _ = prev.cancel_tx.send(());
                        }
                        if tokio::time::timeout(config.shutdown_timeout + Duration::from_secs(2), async {
                            while !prev.finished.load(Ordering::Acquire) {
                                prev.done.notified().await;
                            }
                        })
                        .await
                        .is_err()
                        {
                            // Do not switch channels while the old query can still emit events.
                            prev.tool_cancel.cancel();
                            if let Some(process) = &prev.process {
                                process.kill().await;
                            }
                            let _ = prev.cancel_tx.send(());
                            tokio::time::timeout(
                                config.rpc_timeout + config.shutdown_timeout + Duration::from_secs(2),
                                async {
                                    while !prev.finished.load(Ordering::Acquire) {
                                        prev.done.notified().await;
                                    }
                                },
                            )
                            .await
                            .map_err(|_| ProviderError::Transport {
                                message:
                                    "old Claude turn did not finish cleanup after termination; refusing channel handoff"
                                        .to_owned(),
                                retryable: true,
                            })?;
                        }
                    }
                }

                let mut guard = session_entry.state.lock().await;
                *session_entry.cache_baseline.lock().expect("cache baseline") = None;
                guard.thinking = options.thinking;
                if !model_id.is_empty() {
                    guard.model_id = model_id.clone();
                }
                if !workspace_root.is_empty() {
                    guard.workspace_root = workspace_root.clone();
                }
                if !system_layers.is_empty() {
                    guard.system_layers = system_layers.clone();
                }
                // After a restart: the stored claude_session_id only counts while there is no native session in memory.
                if let Some(restore) = options.restore_session_id.as_deref() {
                    let restore = restore.trim();
                    if options.resume_session_at.is_some()
                        && guard.claude_session_id.as_deref().is_some_and(|id| id != restore)
                    {
                        return Err(ProviderError::Protocol {
                            message: "UNSAFE_REWIND_ANCHOR: the native Claude session changed before rewind".to_owned(),
                        });
                    }
                    if !restore.is_empty() && guard.claude_session_id.is_none() {
                        guard.claude_session_id = Some(restore.to_owned());
                    }
                }

                if channel == ClaudeChannel::InteractiveCli
                    && (!options.image_content.is_empty() || options.resume_session_at.is_some())
                {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "Interactive Claude CLI does not support images or rewind; select an SDK channel"
                            .into(),
                    });
                }
                if let Some(native) = guard.claude_session_id.as_deref() {
                    let interactive = channel == ClaudeChannel::InteractiveCli;
                    let known_other_profile = guard.process_selfcheck.is_some()
                        && (guard.process_channel == ClaudeChannel::InteractiveCli) != interactive;
                    let is_interactive_transcript = harness_process::user_home()
                        .and_then(|home| {
                            resolve_claude_transcript_path(
                                native,
                                Path::new(&guard.workspace_root),
                                Some(&home.join(".harness").join("claude-cli")),
                            )
                        })
                        .is_some_and(|p| p.is_file());
                    if known_other_profile || (!interactive && is_interactive_transcript) {
                        return Err(ProviderError::CapabilityUnsupported { capability: "旧会话属于另一 Claude 配置目录；请切回原通道或新建 Harness 会话 / Native conversation belongs to a different Claude profile".into() });
                    }
                }
                let needs_spawn =
                    guard.process_channel != channel || guard.process.as_ref().is_none_or(|p| p.is_closed());
                // The start gate serializes real turns and keepalive. Rewind still
                // needs the adopted bridge's anchor/diagnostic state for this turn.
                let mut refresh_adopted = false;
                if !needs_spawn && options.resume_session_at.is_none() {
                    if let (Some(adopted), Some(client), Some(native_id)) =
                        (&guard.adopted_bridge, &guard.process, &guard.claude_session_id)
                    {
                        if client.pending_rpcs.lock().expect("pending RPCs").is_empty() {
                            if let Ok(status) = client.call_rpc("status", json!({}), config.rpc_timeout).await {
                                if status["session_id"].as_str() == Some(native_id) {
                                    refresh_adopted = match status["hot_replace_ready"].as_bool() {
                                        Some(ready) => ready,
                                        None if adopted.legacy_ready(&status) => {
                                            // The deployed bridge closes its detached SDK/quota
                                            // drain within 1.5s of the result. The summary is
                                            // published after the drain was started.
                                            if let Some(at) = status["last_turn_summary"]["at_ms"].as_u64() {
                                                let elapsed = std::time::SystemTime::now()
                                                    .duration_since(std::time::UNIX_EPOCH)
                                                    .unwrap_or_default()
                                                    .as_millis()
                                                    .saturating_sub(u128::from(at));
                                                if elapsed < 1500 {
                                                    tokio::time::sleep(Duration::from_millis((1500 - elapsed) as u64))
                                                        .await;
                                                }
                                                true
                                            } else {
                                                false
                                            }
                                        }
                                        None => false,
                                    };
                                }
                            }
                            refresh_adopted &= client.pending_rpcs.lock().expect("pending RPCs").is_empty();
                        }
                    }
                }
                let needs_spawn =
                    needs_spawn || refresh_adopted || guard.process.as_ref().is_some_and(|client| client.is_closed());
                if needs_spawn {
                    let anchors = refresh_adopted.then(|| {
                        (std::mem::take(&mut guard.safe_rewind_anchors), guard.last_safe_rewind_anchor.take())
                    });
                    guard.cleanup_process_and_files().await;
                    if let Some((observed, last)) = anchors {
                        guard.safe_rewind_anchors = observed;
                        guard.last_safe_rewind_anchor = last;
                    }
                }

                let mcp_bundle =
                    build_mcp_bundle(&session_id, &config, options.mcp_env.as_ref(), &mut guard.mcp_config_file)?;

                if needs_spawn {
                    let cwd_path = PathBuf::from(&guard.workspace_root);
                    let script = config.bridge_script.as_deref().ok_or_else(|| {
                        let msg = "claude-bridge script (bridge/claude/main.mjs) not found".to_owned();
                        let degraded = ClaudeSelfCheckReport::degraded(msg.clone());
                        publish_check(&degraded);
                        ProviderError::Protocol { message: msg }
                    })?;

                    let sys_prompt = guard.system_layers.join("\n\n");
                    let norm_model = normalize_claude_model(&guard.model_id);
                    let mut init_params = json!({
                        "cwd": harness_process::path_for_node(&cwd_path).to_string_lossy(),
                        "model": norm_model,
                        "enable_thinking_tail_strip": config.enable_thinking_tail_strip,
                    });
                    if !sys_prompt.trim().is_empty() {
                        init_params["system_prompt"] = json!(sys_prompt);
                    }
                    if let Some(ref cli_exe) = config.cli_executable {
                        init_params["cli_executable"] =
                            json!(harness_process::path_for_node(cli_exe).to_string_lossy());
                    }
                    if let Some(ref csid) = guard.claude_session_id {
                        init_params["session_id"] = json!(csid);
                    }
                    if let Some(ref mb) = mcp_bundle {
                        init_params["mcp_servers"] = mb.mcp_servers.clone();
                        init_params["mcp_config_path"] = json!(mb.mcp_config_path.to_string_lossy());
                    }

                    drop(guard);
                    // A handoff/model switch closes the old conversation in the background;
                    // its keeper bridge must be stopped before the same id is spawned again.
                    let pending =
                        closing_by_session.lock().expect("closing by session").remove(&session_id).unwrap_or_default();
                    for mut closed in pending {
                        let _ =
                            tokio::time::timeout(config.shutdown_timeout + Duration::from_secs(10), closed.changed())
                                .await;
                    }
                    let node_bin = resolve_node_bin(config.node_bin.as_deref());
                    let spawned = match runner.spawn_session(&session_id, &node_bin, script, &cwd_path, &env_vars) {
                        Ok(s) => s,
                        Err(e) => {
                            let degraded = ClaudeSelfCheckReport::degraded(e.to_string());
                            publish_check(&degraded);
                            return Err(e);
                        }
                    };
                    let client = BridgeProcessClient::start(spawned, quota.clone(), kills);
                    let init_res = match client.call_rpc("initialize", init_params, config.init_timeout).await {
                        Ok(res) => res,
                        Err(e) => {
                            client.kill().await;
                            let degraded =
                                ClaudeSelfCheckReport::degraded(format!("claude-bridge initialize failed: {e}"));
                            publish_check(&degraded);
                            return Err(e);
                        }
                    };

                    let report = parse_selfcheck_from_init_result(&init_res, config.enable_thinking_tail_strip);
                    publish_check(&report);
                    guard = session_entry.state.lock().await;
                    if cancel.is_cancelled()
                        || !sessions
                            .lock()
                            .expect("sessions")
                            .get(&session_id)
                            .is_some_and(|current| Arc::ptr_eq(current, &session_entry))
                    {
                        client.kill().await;
                        return Err(ProviderError::Cancelled);
                    }
                    guard.pending_warnings = report.warnings.clone();
                    guard.emitted_startup_warnings = false;

                    if !report.available {
                        let msg =
                            report.error.clone().unwrap_or_else(|| "Claude bridge transport unavailable".to_owned());
                        client.kill().await;
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!("claude_bridge: {msg}"),
                        });
                    }

                    guard.process = Some(client);
                    guard.process_channel = channel;
                    guard.process_selfcheck = Some(report);
                }

                let client = guard.process.clone().ok_or_else(|| ProviderError::Transport {
                    message: "claude-bridge process unavailable".to_owned(),
                    retryable: false,
                })?;

                let rewind_to = options.resume_session_at.as_deref();
                let active_caps = &guard.process_selfcheck.as_ref().expect("live Claude selfcheck").capabilities;
                if rewind_to.is_some() && !active_caps.rewind_available {
                    let reason = guard
                        .process_selfcheck
                        .as_ref()
                        .and_then(|r| r.error.clone())
                        .unwrap_or_else(|| "rewind_available=false (degraded to window-handoff only)".to_owned());
                    return Err(ProviderError::CapabilityUnsupported { capability: format!("rewind_to: {reason}") });
                }

                let effective_prompt = match options.system_squash.as_deref().filter(|s| !s.trim().is_empty()) {
                    Some(sq) => format!("[Rewind-Squash Summary]\n{sq}\n\n{user_prompt}"),
                    None => user_prompt.clone(),
                };

                let norm_model = normalize_claude_model(&guard.model_id);
                let (effort_opt, max_think_opt) = options
                    .effort_levels
                    .as_deref()
                    .and_then(|levels| crate::capabilities::advertised_upper_effort(levels, guard.thinking))
                    .map(bridge_effort_params)
                    .unwrap_or_else(|| thinking_level_to_bridge_params(&norm_model, guard.thinking));
                let mut turn_params = json!({
                    "prompt": effective_prompt,
                    "model": norm_model,
                    "streaming_input": options.streaming_input,
                    "poll_quota": options.poll_quota,
                });
                if runner.supports_hot_attach() {
                    turn_params["turn_id"] = json!(run_id);
                }
                if options.poll_quota {
                    turn_params["quota_run_id"] = json!(run_id);
                }
                let tail_strip_guard = *session_entry.tail_strip_guard.lock().expect("tail_strip_guard");
                if tail_strip_guard.strikes > 0 {
                    turn_params["tail_strip_guard"] = json!(tail_strip_guard);
                }
                if !options.image_content.is_empty() {
                    let mut content = vec![json!({"type":"text","text":effective_prompt})];
                    content.extend(options.image_content.clone());
                    turn_params["prompt"] = json!(content);
                    turn_params["streaming_input"] = json!(true);
                }
                if let Some(ttl) = options.cache_ttl_secs {
                    turn_params["env"] = json!({"CLAUDE_CODE_PROMPT_CACHE_TTL":if ttl==3600{"1h"}else{"5m"}});
                }
                if let Some(handoff) =
                    options.context_handoff.as_ref().filter(|_| channel != ClaudeChannel::InteractiveCli)
                {
                    turn_params["context_handoff"] = handoff.0.clone();
                }
                if let Some(endpoint) = &options.input_boundary_endpoint {
                    turn_params["input_boundary_endpoint"] = json!(endpoint);
                }
                if let Some(endpoint) = &options.team_updates_endpoint {
                    turn_params["team_updates_endpoint"] = json!(endpoint);
                }
                if options.team_resume {
                    turn_params["team_resume"] = json!(true);
                }
                if options.team_root {
                    turn_params["team_root"] = json!(true);
                }
                if let Some(eff) = effort_opt {
                    turn_params["effort"] = json!(eff);
                }
                if let Some(mt) = max_think_opt {
                    turn_params["max_thinking_tokens"] = json!(mt);
                }
                if let Some(ref csid) = guard.claude_session_id {
                    turn_params["session_id"] = json!(csid);
                }
                if let Some(anchor) = rewind_to {
                    turn_params["resume_session_at"] = json!(anchor);
                    if let Some(path) = guard.claude_session_id.as_deref().and_then(|id| {
                        resolve_claude_transcript_path(
                            id,
                            Path::new(&guard.workspace_root),
                            rewind_config_dir.as_deref(),
                        )
                    }) {
                        turn_params["transcript_path"] = json!(path);
                    }
                }
                let sys_prompt = guard.system_layers.join("\n\n");
                if !sys_prompt.trim().is_empty() {
                    turn_params["system_prompt"] = json!(sys_prompt);
                }
                if let Some(ref mb) = mcp_bundle {
                    turn_params["mcp_servers"] = mb.mcp_servers.clone();
                    turn_params["mcp_config_path"] = json!(mb.mcp_config_path.to_string_lossy());
                }

                let op_name = if rewind_to.is_some() { "rewind" } else { "send_turn" };

                if let Some(cb) = options.mcp_env.as_ref().and_then(|mcp| mcp.on_turn_tool_cancel.as_ref()) {
                    cb(turn_tool_cancel.clone());
                }
                let (channel_owner, frame_rx) = client.install_turn_channel()?;
                let starting_turn = StartingClaudeTurn {
                    client: Arc::clone(&client),
                    channel_owner,
                    tool_cancel: turn_tool_cancel.clone(),
                    armed: true,
                };
                drop(guard);
                let ack = client.call_rpc(op_name, turn_params, config.rpc_timeout).await;
                guard = session_entry.state.lock().await;
                if let Err(e) = ack {
                    client.clear_turn_channel(channel_owner);
                    guard.cleanup_process_and_files().await;
                    return Err(e);
                }

                let startup_warnings = if !guard.emitted_startup_warnings {
                    guard.emitted_startup_warnings = true;
                    guard.pending_warnings.clone()
                } else {
                    Vec::new()
                };
                let ws_root_for_strip = guard.workspace_root.clone();
                drop(guard);
                (
                    client,
                    channel_owner,
                    frame_rx,
                    ClaudeStreamParser::new().with_defer_finished(true),
                    Some(starting_turn),
                    startup_warnings,
                    ws_root_for_strip,
                )
            };

            let (ev_tx, ev_rx) = mpsc::unbounded_channel();
            for w in startup_warnings {
                let _ = ev_tx.send(Ok(BackendEvent::Warning { message: format!("[{}] {}", w.code, w.message) }));
            }

            let parked = Arc::new(tokio::sync::watch::channel(None).0);
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            let cancel_started_flag = Arc::new(AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let finished_flag = Arc::new(AtomicBool::new(false));
            let (settled_tx, settled) = tokio::sync::watch::channel(());
            {
                active_turns.lock().expect("active_turns").insert(
                    session_id.clone(),
                    ActiveClaudeTurnControl {
                        parked: parked.clone(),
                        run_id: run_id.clone(),
                        cancel_tx,
                        cancel_started: Arc::clone(&cancel_started_flag),
                        done: Arc::clone(&done_notify),
                        finished: Arc::clone(&finished_flag),
                        settled,
                        process: Some(Arc::clone(&client)),
                        tool_cancel: turn_tool_cancel.clone(),
                    },
                );
            }

            let session_entry_bg = Arc::clone(&session_entry);
            let capabilities_bg = Arc::clone(&capabilities_arc);
            let active_turns_bg = Arc::clone(&active_turns);
            let session_id_bg = session_id.clone();
            let activity = options.mcp_env.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();

            tokio::spawn(async move {
                let _turn_tool_guard = turn_tool_guard;
                let _settled = settled_tx;
                let mut reached_idle = false;
                let mut terminal_fault = false;
                let mut parser = initial_parser;
                let mut was_cancelled = false;
                let mut cancel_count = 0usize;
                let mut terminal_announced = false;
                let mut cache_baseline_available = false;
                let mut turn_deadline = tokio::time::Instant::now() + config.turn_timeout;

                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = cancel.cancelled(), if !was_cancelled => {
                            was_cancelled = true;
                            cancel_started_flag.store(true, Ordering::Release);
                            cancel_count += 1;
                            turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.shutdown_timeout + Duration::from_secs(2));
                            client.interrupt("cancellation_token", config.rpc_timeout);
                            continue;
                        }
                        Some(_) = cancel_rx.recv() => {
                            was_cancelled = true;
                            cancel_started_flag.store(true, Ordering::Release);
                            cancel_count += 1;
                            if cancel_count >= 2 {
                                turn_tool_cancel.cancel();
                                client.kill().await;
                                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                break;
                            } else {
                                turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.shutdown_timeout + Duration::from_secs(2));
                                client.interrupt("signal_cancel", config.rpc_timeout);
                                continue;
                            }
                        }
                        _ = async {
                            if was_cancelled || terminal_fault {
                                tokio::time::sleep_until(turn_deadline).await;
                            } else {
                                activity.idle_until(turn_deadline, config.turn_timeout).await;
                            }
                        } => {
                            turn_tool_cancel.cancel();
                            client.kill().await;
                            let error = if was_cancelled {
                                ProviderError::Cancelled
                            } else {
                                ProviderError::Transport {
                                    message: if terminal_fault {
                                        "claude-bridge entered terminal fault state without a fatal error diagnostic".to_owned()
                                    } else {
                                        format!("claude-bridge turn timed out after {:?}", config.turn_timeout)
                                    },
                                    retryable: true,
                                }
                            };
                            let _ = ev_tx.send(Err(error));
                            break;
                        }
                        maybe_frame = frame_rx.recv() => match maybe_frame {
                            Some(f) => {
                                // The limit is for silence: as long as the bridge sends frames (a model with many tool steps) the deadline moves, so that
                                // long tasks are not killed after 10 minutes.
                                // Idle-based turn timeout: any bridge frame extends the deadline unless cancelling or faulted.
                                if !was_cancelled && !terminal_fault {
                                    turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                                }
                                f
                            }
                            None => BridgeOutputFrame::StdoutClosed(None),
                        }
                    };

                    match frame {
                        BridgeOutputFrame::StdoutClosed(detail) => {
                            if was_cancelled {
                                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                            } else {
                                for ev in parser.finish_on_eof(detail.as_deref()) {
                                    let _ = ev_tx.send(ev);
                                }
                            }
                            break;
                        }
                        BridgeOutputFrame::Event(val) => {
                            let ev_name = val.get("event").and_then(Value::as_str).unwrap_or("");
                            if ev_name == "hot_parked" {
                                parked.send_replace(val["data"]["deploy_id"].as_u64());
                                continue;
                            }
                            if ev_name == "hot_fence" {
                                let Some(deploy_id) = val["data"]["deploy_id"].as_u64() else { continue };
                                // No half terminal, pending RPC, or rewind may cross the cut.
                                let guard = session_entry_bg.state.lock().await;
                                if *parked.borrow() == Some(deploy_id)
                                    && !was_cancelled
                                    && !terminal_fault
                                    && !parser.has_finished()
                                    && !terminal_announced
                                    && parser.pending_finished.is_none()
                                    && parser.claude_session_id.is_some()
                                    && client.pending_rpcs.lock().unwrap().is_empty()
                                {
                                    let batch = ClaudeRunningBatch {
                                        session_id: session_id_bg.clone(),
                                        run_id: run_id.clone(),
                                        channel,
                                        model_id: guard.model_id.clone(),
                                        workspace_root: guard.workspace_root.clone(),
                                        thinking: guard.thinking,
                                        system_layers: guard.system_layers.clone(),
                                        safe_rewind_anchors: guard.safe_rewind_anchors.clone(),
                                        last_safe_rewind_anchor: guard.last_safe_rewind_anchor.clone(),
                                        last_assistant_uuid: guard.last_assistant_uuid.clone(),
                                        selfcheck: guard.process_selfcheck.clone().expect("initialized active bridge"),
                                        mcp_file: guard.mcp_config_file.clone(),
                                        parser: parser.clone(),
                                        tail_guard: *session_entry_bg.tail_strip_guard.lock().unwrap(),
                                        next_rpc: client.req_seq.load(Ordering::Relaxed),
                                        capture_cache_baseline: options.capture_cache_baseline,
                                        strip_for_turn,
                                    };
                                    let _ = ev_tx.send(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                                        item: NativeItem {
                                            backend: "claude-bridge".into(),
                                            kind: "keeper_fence".into(),
                                            payload: json!({"deploy_id":deploy_id,"provider":batch}),
                                        },
                                    })));
                                }
                                continue;
                            }
                            let is_idle_transition = ev_name == "state_changed"
                                && val.get("data").and_then(|d| d.get("to")).and_then(Value::as_str) == Some("Idle");
                            let is_terminal_fault_transition = ev_name == "state_changed"
                                && matches!(
                                    val.get("data").and_then(|d| d.get("to")).and_then(Value::as_str),
                                    Some("Failed" | "Uncertain" | "Closed")
                                );

                            if ev_name == "turn_completed" {
                                terminal_announced = true;
                                cache_baseline_available =
                                    val["data"]["cache_baseline_available"].as_bool() == Some(true);
                            }
                            let parsed = parser.feed_value(&val);
                            if let Some(guard) = parser.tail_strip_guard {
                                *session_entry_bg.tail_strip_guard.lock().expect("tail_strip_guard") = guard;
                            }
                            {
                                let mut g = session_entry_bg.state.lock().await;
                                if let Some(adopted) = g.adopted_bridge.as_mut() {
                                    adopted.observe(&val);
                                }
                                if ev_name == "window_handoff" {
                                    g.last_assistant_uuid = None;
                                    g.last_safe_rewind_anchor = None;
                                    g.safe_rewind_anchors.clear();
                                }
                                if let Some(csid) = parser.claude_session_id() {
                                    g.claude_session_id = Some(csid.to_owned());
                                }
                                if let Some(luuid) = parser.last_assistant_uuid() {
                                    g.last_assistant_uuid = Some(luuid.to_owned());
                                }
                                if let Some(anchor) = parser.safe_rewind_anchor() {
                                    g.last_safe_rewind_anchor = Some(anchor.to_owned());
                                }
                                for anchor in parser.observed_safe_anchors() {
                                    if !g.safe_rewind_anchors.contains(anchor) {
                                        g.safe_rewind_anchors.push(anchor.clone());
                                    }
                                }
                            }

                            let mut saw_fatal_err = false;
                            for item in parsed {
                                if item.is_err() {
                                    saw_fatal_err = true;
                                }
                                let _ = ev_tx.send(item);
                            }

                            if saw_fatal_err {
                                if was_cancelled {
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                }
                                break;
                            }

                            if is_idle_transition && !terminal_fault {
                                reached_idle = true;
                                let live_caps = capabilities_bg.lock().expect("capabilities").clone();
                                // Do not create another process-local strip/cache
                                // comparison on a bridge waiting to be retired.
                                let (adopted, anchors) = {
                                    let state = session_entry_bg.state.lock().await;
                                    (
                                        state.adopted_bridge.is_some(),
                                        runner.supports_hot_attach().then(|| state.safe_rewind_anchors.clone()),
                                    )
                                };
                                let can_strip = !adopted
                                    && channel != ClaudeChannel::InteractiveCli
                                    && config.enable_thinking_tail_strip
                                    && strip_for_turn
                                    && config.auto_strip_tail_on_idle
                                    && !matches!(&parser.pending_finished, Some(ModelEvent::Finished { native_finish_reason: Some(reason), .. }) if reason == "harness_batch_boundary_end")
                                    && session_entry_bg.apply_capabilities(live_caps).can_tail_strip_thinking;
                                if can_strip && !was_cancelled {
                                    if let Some(csid) = parser.claude_session_id() {
                                        if let Some(tpath) = resolve_claude_transcript_path(
                                            csid,
                                            Path::new(&ws_root_for_strip),
                                            rewind_config_dir.as_deref(),
                                        ) {
                                            if tpath.is_file() {
                                                let mut strip_params = json!({
                                                    "transcript_path": tpath.to_string_lossy(),
                                                    "dry_run": false,
                                                    "drain_timeout_ms": 2500,
                                                });
                                                if let Some(anchors) = &anchors {
                                                    strip_params["protected_uuids"] = json!(anchors);
                                                }
                                                match client
                                                    .call_rpc("strip_tail", strip_params, config.rpc_timeout)
                                                    .await
                                                {
                                                    Ok(res) => {
                                                        if res.get("changed").and_then(Value::as_bool) == Some(false)
                                                            && res.get("reason").and_then(Value::as_str)
                                                                == Some("quota_query_draining")
                                                        {
                                                            let _ = ev_tx.send(Ok(BackendEvent::Warning {
                                                                message: "[TAIL_STRIP_SKIPPED] quota_query_draining"
                                                                    .to_owned(),
                                                            }));
                                                        }
                                                    }
                                                    Err(err) => {
                                                        let _ = ev_tx.send(Ok(BackendEvent::Warning {
                                                            message: format!("[TAIL_STRIP_SKIPPED] {err}"),
                                                        }));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                // Node queues strip diagnostics before its RPC response. Deliver them before Finished.
                                while let Ok(frame) = frame_rx.try_recv() {
                                    if let BridgeOutputFrame::Event(value) = frame {
                                        for item in parser.feed_value(&value) {
                                            let _ = ev_tx.send(item);
                                        }
                                    }
                                }
                                if !was_cancelled && cache_baseline_available && options.capture_cache_baseline {
                                    if let Some(id) = parser.claude_session_id() {
                                        if let Some(path) = resolve_claude_transcript_path(
                                            id,
                                            Path::new(&ws_root_for_strip),
                                            rewind_config_dir.as_deref(),
                                        ) {
                                            match client
                                                .call_rpc(
                                                    "cache_baseline",
                                                    json!({"transcript_path":path}),
                                                    config.rpc_timeout,
                                                )
                                                .await
                                            {
                                                Ok(value) => {
                                                    if let Ok(recipe) = serde_json::from_value(value) {
                                                        *session_entry_bg
                                                            .cache_baseline
                                                            .lock()
                                                            .expect("cache baseline") = Some(ClaudeCacheBaseline {
                                                            native_id: id.to_owned(),
                                                            channel,
                                                            recipe,
                                                        });
                                                    }
                                                }
                                                // Without this the baseline is silently never stored, and the keep-alive does not survive a restart.
                                                Err(error) => eprintln!("claude cache baseline {id}: {error}"),
                                            }
                                        }
                                    }
                                }
                                if was_cancelled {
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                } else if let Some(fin_item) = parser.flush_on_idle() {
                                    reached_idle = fin_item.is_ok();
                                    let _ = ev_tx.send(fin_item);
                                } else if !parser.has_finished() {
                                    reached_idle = false;
                                    // Idle without result/turn_completed must fail explicitly, never end as a silent empty turn.
                                    let _ = ev_tx.send(Err(ProviderError::Transport {
                                        message: "claude-bridge reached Idle without a result/turn_completed (refusing silent truncation)".to_owned(),
                                        retryable: true,
                                    }));
                                }
                                break;
                            }

                            if is_terminal_fault_transition {
                                // Fatal error follows state_changed. Consume it, but invalidate immediately.
                                terminal_fault = true;
                                client.closed.store(true, Ordering::Release);
                                turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.rpc_timeout);
                            }
                        }
                    }
                }

                turn_tool_cancel.cancel();
                if !reached_idle || client.is_closed() {
                    client.kill().await;
                    let mut g = session_entry_bg.state.lock().await;
                    if g.process.as_ref().is_some_and(|p| Arc::ptr_eq(p, &client)) {
                        g.cleanup_process_and_files().await;
                    }
                }
                client.clear_turn_channel(channel_owner);
                {
                    let mut turns = active_turns_bg.lock().expect("active_turns");
                    if turns.get(&session_id_bg).is_some_and(|c| c.run_id == run_id) {
                        turns.remove(&session_id_bg);
                    }
                }
                finished_flag.store(true, Ordering::Release);
                done_notify.notify_one();
            });

            // No await between spawn and disarm: ownership transfers atomically with
            // respect to cancellation of this future by an outer tokio::select!.
            if let Some(ref mut start) = starting_turn {
                start.armed = false;
            }
            Ok(Box::pin(ChannelBackendStream { rx: ev_rx }) as BackendStream)
        })
    }
}
