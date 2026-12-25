//! One turn from its start to its last event.

use std::collections::HashSet;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use super::super::resident_stream::{kill_and_remove_resident, run_resident_turn_attempt};
use super::super::{
    agent_name_for_session, bucket_for_model, build_agent_markdown, build_turn_argv, build_turn_settings,
    default_harness_tools, emit_resident_rate_limited, encode_stdin_user_message, ensure_harness_mcp_registered_with,
    format_interrupted_resume_prefix, kill_off_worker, resolve_agy_bin, warn_resident_fallback, without_browser,
    write_owned_session_agent, IncrementalTranscriptReader, KillTree, ResidentTurnOutcome,
};
use super::keepalive::AgyLaunch;
use super::{ActiveTurnControl, AgyBridge};
use crate::{AgyMcpSessionEnv, AgyStreamParser, AgyTurnOptions, BackendStream, BoxFuture, SpawnedAgyTurn};

struct ChannelBackendStream {
    rx: mpsc::UnboundedReceiver<Result<BackendEvent, ProviderError>>,
}

impl Stream for ChannelBackendStream {
    type Item = Result<BackendEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl AgyBridge {
    /// Starts one turn as a single `-p` call.
    pub fn run_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            AgyTurnOptions { mcp_env, resident: false },
            cancel,
        )
    }

    /// Starts one turn. With `AgyTurnOptions::resident` in the resident process, which falls back to `-p` when it fails.
    pub fn run_turn_with_options(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: AgyTurnOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_inner(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            options,
            cancel,
            false,
        )
    }

    /// Run a direct subagent turn with explicitly scoped per-step and turn-total usage.
    pub fn run_subagent_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_turn_inner(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            AgyTurnOptions { mcp_env, resident: false },
            cancel,
            true,
        )
    }

    fn run_turn_inner(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: AgyTurnOptions,
        cancel: CancellationToken,
        scoped_usage: bool,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let AgyTurnOptions { mcp_env, resident } = options;
        let session_id = session_id.into();
        let run_id = run_id.into();
        let model_id = model_id.into();
        let workspace_root = workspace_root.into();
        let user_prompt = user_prompt.into();
        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let concurrency = Arc::clone(&self.concurrency);
        let active_turns = Arc::clone(&self.active_turns);
        let resident_sessions = Arc::clone(&self.resident_sessions);
        let disabled_residents = Arc::clone(&self.disabled_residents);
        let live_pids = Arc::clone(&self.live_pids);
        let keepalive_launches = Arc::clone(&self.keepalive_launches);
        let usage_probe = Arc::clone(&self.usage_probe);

        let known_version = Arc::clone(&self.version);
        let session_state = self.ensure_session_state(&session_id, &model_id, &workspace_root, &system_layers);

        Box::pin(async move {
            let setup_runner = Arc::clone(&runner);
            let setup_config = config.clone();
            let setup = tokio::task::spawn_blocking(move || {
                let bin = resolve_agy_bin(setup_config.agy_bin.as_deref());
                let version = known_version.of(&bin, || setup_runner.version(&bin))?;
                if setup_config.auto_register_mcp {
                    if let (Some(cfg), Some(script)) =
                        (setup_config.mcp_config_path.as_deref(), setup_config.mcp_server_script.as_deref())
                    {
                        ensure_harness_mcp_registered_with(cfg, script, |abs| setup_runner.mcp_add(&bin, abs))?;
                    }
                }
                Ok::<_, ProviderError>(version)
            });
            let agy_version = tokio::select! {
                _=cancel.cancelled()=>return Err(ProviderError::Cancelled),
                result=tokio::time::timeout(config.startup_timeout,setup)=>result
                    .map_err(|_|ProviderError::Transport{message:"AGY_TIMEOUT: initialization deadline exceeded，可重试".into(),retryable:true})?
                    .map_err(|e|ProviderError::Transport{message:e.to_string(),retryable:true})??,
            };
            if model_id.trim().is_empty() {
                return Err(ProviderError::Protocol { message: "agy-bridge requires explicit model_id".to_owned() });
            }

            let prev_turn = { active_turns.lock().expect("active_turns").get(&session_id).cloned() };
            if let Some(prev) = prev_turn {
                let notified = prev.done.notified();
                tokio::pin!(notified);
                // Register waiter BEFORE checking `finished` to avoid tokio::sync::Notify lost wakeup.
                notified.as_mut().enable();
                if !prev.finished.load(std::sync::atomic::Ordering::Acquire) {
                    if !prev.cancel_started.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        let _ = prev.cancel_tx.send(());
                    }
                    tokio::select! {
                        _ = notified => {}
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(config.tool_grace_period + Duration::from_secs(2)) => {}
                    }
                }
            }

            let permit = tokio::select! {
                _=cancel.cancelled()=>return Err(ProviderError::Cancelled),
                result=tokio::time::timeout(config.startup_timeout,concurrency.acquire_owned())=>result
                    .map_err(|_|ProviderError::Transport{message:"AGY_TIMEOUT: concurrency wait deadline exceeded，可重试".into(),retryable:true})?
                    .map_err(|_|ProviderError::Protocol{message:"agy concurrency semaphore closed".into()})?,
            };

            let agent_name = agent_name_for_session(&session_id);
            let default_tools;
            let tools = if let Some(mcp) = &mcp_env {
                mcp.tool_definitions.as_ref()
            } else {
                default_tools = default_harness_tools();
                &default_tools
            };
            if let Some(agents_dir) = config.agents_dir.as_deref() {
                let md = build_agent_markdown(&agent_name, &system_layers, &workspace_root, tools);
                write_owned_session_agent(agents_dir, &session_id, &md, config.agent_owner.as_deref())?;
            }

            let (conv_id, effective_prompt, allow_rules) = {
                let mut g = session_state.lock().expect("session_state");
                let prompt = if g.was_interrupted {
                    g.was_interrupted = false;
                    let tool = g.last_active_tool.take();
                    format_interrupted_resume_prefix(tool.as_deref(), &user_prompt)
                } else {
                    user_prompt
                };
                let mut rules = config.extra_allow_rules.clone();
                for r in &g.extra_allow_rules {
                    if !rules.contains(r) {
                        rules.push(r.clone());
                    }
                }
                (g.conversation_id.clone(), prompt, rules)
            };
            let settings_json = build_turn_settings(tools, &allow_rules);
            let stdin_payload = encode_stdin_user_message(&effective_prompt);

            let mut env_vars = Vec::from_iter(without_browser());
            let turn_tool_cancel = CancellationToken::new();
            if let Some(ref mcp) = mcp_env {
                env_vars.push(("HARNESS_MCP_ENDPOINT".to_owned(), mcp.endpoint.clone()));
                env_vars.push(("HARNESS_MCP_TOKEN".to_owned(), mcp.token.clone()));
                if let Some(id) = &mcp.catalog_id {
                    env_vars.push(("HARNESS_MCP_CATALOG".to_owned(), id.clone()));
                }

                if let Some(ref cb) = mcp.on_turn_tool_cancel {
                    cb(turn_tool_cancel.clone());
                }
            }

            let (ev_tx, ev_rx) = mpsc::unbounded_channel();
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            let cancel_started_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let finished_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let retire_resident = {
                let mut turns = active_turns.lock().expect("active_turns");
                let enabled = resident && !disabled_residents.lock().expect("disabled_residents").contains(&session_id);
                let retire = enabled.then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
                turns.insert(
                    session_id.clone(),
                    ActiveTurnControl {
                        run_id: run_id.clone(),
                        cancel_tx,
                        cancel_started: Arc::clone(&cancel_started_flag),
                        done: Arc::clone(&done_notify),
                        finished: Arc::clone(&finished_flag),
                        resident_cancel: retire.as_ref().map(|_| cancel.clone()),
                        retire_resident: retire.clone(),
                    },
                );
                retire
            };

            let bin = resolve_agy_bin(config.agy_bin.as_deref());
            let cwd = PathBuf::from(&workspace_root);

            tokio::spawn(async move {
                let _permit = permit;
                let mut attempt = 0usize;
                let mut current_conv = conv_id;
                let mut turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                let activity = mcp_env.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();
                let idle_timeout = config.turn_timeout.min(config.idle_timeout);

                let mut run_print_loop = true;
                if retire_resident.is_some() {
                    if let Ok(baseline_args) =
                        build_turn_argv(&model_id, &agent_name, current_conv.as_deref(), &settings_json)
                    {
                        keepalive_launches.lock().expect("keepalive launches").insert(
                            session_id.clone(),
                            AgyLaunch {
                                args: baseline_args,
                                cwd: cwd.clone(),
                                env: env_vars.clone(),
                                version: agy_version.clone(),
                            },
                        );
                    }
                    let outcome = run_resident_turn_attempt(
                        &config,
                        &runner,
                        &resident_sessions,
                        &session_state,
                        &session_id,
                        &model_id,
                        &agent_name,
                        &agy_version,
                        &cwd,
                        &settings_json,
                        &env_vars,
                        &mcp_env,
                        &effective_prompt,
                        current_conv.clone(),
                        &turn_tool_cancel,
                        &cancel,
                        &mut cancel_rx,
                        &cancel_started_flag,
                        retire_resident.as_deref().expect("resident control"),
                        &ev_tx,
                    )
                    .await;
                    match outcome {
                        ResidentTurnOutcome::Completed | ResidentTurnOutcome::Cancelled => {
                            run_print_loop = false;
                        }
                        ResidentTurnOutcome::RateLimited { message, conv_id: rl_conv, had_side_effects, last_tool } => {
                            emit_resident_rate_limited(
                                &model_id,
                                message,
                                rl_conv,
                                had_side_effects,
                                last_tool,
                                &usage_probe,
                                &session_state,
                                &ev_tx,
                            )
                            .await;
                            run_print_loop = false;
                        }
                        ResidentTurnOutcome::FallbackToPrint(reason) => {
                            warn_resident_fallback(&reason, &session_id, &ev_tx);
                            turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                        }
                        ResidentTurnOutcome::FailedAfterDispatch(reason) => {
                            let _ = ev_tx.send(Err(ProviderError::Transport {
                                message: format!(
                                    "AGY_RESIDENT_NOT_REPLAYED: 常驻回合投递后失败或投递状态不明，未重发（{reason}）"
                                ),
                                retryable: false,
                            }));
                            run_print_loop = false;
                        }
                    }
                } else {
                    kill_and_remove_resident(&resident_sessions, &session_id);
                }

                #[allow(clippy::while_immutable_condition)] // a guard; the body leaves with break
                while run_print_loop {
                    let args = match build_turn_argv(&model_id, &agent_name, current_conv.as_deref(), &settings_json) {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = ev_tx.send(Err(e));
                            break;
                        }
                    };

                    keepalive_launches.lock().expect("keepalive launches").insert(
                        session_id.clone(),
                        AgyLaunch {
                            args: args.clone(),
                            cwd: cwd.clone(),
                            env: env_vars.clone(),
                            version: agy_version.clone(),
                        },
                    );
                    let mut parser =
                        AgyStreamParser::new(model_id.clone(), agy_version.clone(), config.brain_dir.clone());
                    parser.conversation_id = current_conv.clone();
                    parser.scoped_usage = scoped_usage;
                    // Resumed transcripts contain earlier turns: never replay their thinking as new output.
                    let _ = parser.poll_thinking_async().await;
                    let host_generation = activity.generation();
                    let (spawn_tx, spawn_rx) = tokio::sync::oneshot::channel();
                    let spawn_runner = Arc::clone(&runner);
                    let spawn_bin = bin.clone();
                    let spawn_cwd = cwd.clone();
                    let spawn_payload = stdin_payload.clone();
                    let spawn_env = env_vars.clone();
                    tokio::task::spawn_blocking(move || {
                        let result = spawn_runner.spawn_turn(&spawn_bin, &args, &spawn_cwd, &spawn_payload, &spawn_env);
                        // A late child must not outlive the timed-out request that owned it.
                        if let Err(Ok(child)) = spawn_tx.send(result) {
                            (child.kill_fn)(child.pid);
                        }
                    });
                    let spawned = tokio::select! {
                        _=cancel.cancelled()=>{let _=ev_tx.send(Err(ProviderError::Cancelled));break;},
                        result=tokio::time::timeout(config.startup_timeout,spawn_rx)=>match result {
                            Ok(Ok(Ok(child)))=>child,
                            Ok(Ok(Err(error)))=>{let _=ev_tx.send(Err(error));break;},
                            _=>{let _=ev_tx.send(Err(ProviderError::Transport{message:"AGY_TIMEOUT: spawn deadline exceeded，可重试".into(),retryable:true}));break;},
                        }
                    };

                    let SpawnedAgyTurn { pid, mut stdout_lines, stderr_handle, wait_handle, kill_fn } = spawned;
                    let kill_fn: KillTree = kill_fn.into();

                    live_pids.lock().expect("live_pids").insert(pid);

                    let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel();
                    std::thread::spawn(move || {
                        let code = wait_handle.join().ok().flatten();
                        let stderr = stderr_handle.join().unwrap_or_default();
                        let _ = exit_tx.send((code, stderr));
                    });

                    let mut we_killed = false;
                    let mut grace_deadline: Option<Pin<Box<tokio::time::Sleep>>> = None;
                    let mut cancel_signal_count = 0usize;
                    let mut exit_info: Option<(Option<i32>, String)> = None;
                    let mut pending_rate_limit: Option<String> = None;
                    let mut stdout_closed = false;
                    let mut idle_deadline = tokio::time::Instant::now() + config.idle_timeout;
                    let mut timed_out = false;
                    let mut reap_deadline = None;
                    let mut thinking_poll = tokio::time::interval(Duration::from_millis(250));
                    let mut thinking_poll_task: Option<
                        tokio::task::JoinHandle<(
                            IncrementalTranscriptReader,
                            HashSet<u64>,
                            Vec<Result<BackendEvent, ProviderError>>,
                        )>,
                    > = None;
                    loop {
                        tokio::select! {
                            _=thinking_poll.tick(), if !timed_out && thinking_poll_task.is_none() => {
                                thinking_poll_task = parser.spawn_thinking_poll();
                            }
                            polled = async {
                                thinking_poll_task.as_mut().expect("checked by guard").await
                            }, if thinking_poll_task.is_some() => {
                                thinking_poll_task = None;
                                match polled {
                                    Ok((reader, seen, items)) => {
                                        parser.restore_thinking_poll(reader, seen);
                                        for item in items { let _ = ev_tx.send(item); }
                                    }
                                    Err(_) => {
                                        parser.restore_thinking_poll(IncrementalTranscriptReader::new(), HashSet::new());
                                    }
                                }
                            }
                            _ = activity.idle_until(turn_deadline.min(idle_deadline), idle_timeout),
                                if !timed_out && !we_killed && cancel_signal_count == 0 => {
                                timed_out=true;we_killed=true;turn_tool_cancel.cancel();kill_off_worker(&kill_fn,pid).await;
                                reap_deadline=Some(tokio::time::Instant::now()+Duration::from_secs(2));
                                let _=ev_tx.send(Err(ProviderError::Transport{message:"AGY_TIMEOUT: no output or turn deadline exceeded，回合失败，可重试".into(),retryable:true}));
                            }
                            _=async {if let Some(deadline)=reap_deadline {tokio::time::sleep_until(deadline).await;}}, if reap_deadline.is_some()=>break,
                            maybe_line = stdout_lines.recv(), if !stdout_closed => {
                                match maybe_line {
                                    Some(line) => {
                                        // Only child output is activity, not the local thinking poll.
                                        if !timed_out && !we_killed && cancel_signal_count == 0 {
                                            let activity = tokio::time::Instant::now();
                                            turn_deadline = activity + config.turn_timeout;
                                            idle_deadline = activity + config.idle_timeout;
                                        }
                                        let was_tool_active = parser.active_tool.is_some();
                                        let events = parser.feed_line(&line);
                                        if let Some(ref cid) = parser.conversation_id {
                                            current_conv = Some(cid.clone());
                                            session_state.lock().expect("session_state").conversation_id = Some(cid.clone());
                                        }
                                        if grace_deadline.is_some() && was_tool_active && parser.active_tool.is_none() && !we_killed {
                                            we_killed = true;
                                            turn_tool_cancel.cancel();
                                            if let Some(ref mcp) = mcp_env {
                                                if let Some(ref tc) = mcp.tool_cancel {
                                                    tc.cancel();
                                                }
                                            }
                                            kill_off_worker(&kill_fn, pid).await;
                                            reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                        }
                                        if parser.emitted_finished {
                                            if let Some(handle) = thinking_poll_task.take() {
                                                if let Ok((reader, seen, items)) = handle.await {
                                                    parser.restore_thinking_poll(reader, seen);
                                                    for item in items { let _ = ev_tx.send(item); }
                                                } else {
                                                    parser.restore_thinking_poll(IncrementalTranscriptReader::new(), HashSet::new());
                                                }
                                            }
                                            let final_thinking = parser.poll_thinking_async().await;
                                            pending_rate_limit = None;
                                            parser.rate_limited_message = None;
                                            let mut final_thinking = Some(final_thinking);
                                            for item in events {
                                                if matches!(item, Ok(BackendEvent::Model(ModelEvent::Finished { .. }))) {
                                                    if let Some(items) = final_thinking.take() {
                                                        for t in items { let _ = ev_tx.send(t); }
                                                    }
                                                }
                                                let _ = ev_tx.send(item);
                                            }
                                            if let Some(items) = final_thinking.take() {
                                                for t in items { let _ = ev_tx.send(t); }
                                            }
                                        } else if let Some(rl) = parser.rate_limited_message.take() {
                                            pending_rate_limit = Some(rl);
                                        } else {
                                            for item in events {
                                                let _ = ev_tx.send(item);
                                            }
                                        }
                                    }
                                    None => {
                                        stdout_closed = true;
                                        if exit_info.is_some() {
                                            break;
                                        }
                                    }
                                }
                            }
                            res = &mut exit_rx, if exit_info.is_none() => {
                                exit_info = Some(res.unwrap_or((None, String::new())));
                                if stdout_closed {
                                    break;
                                }
                            }
                            _ = cancel.cancelled(), if cancel_signal_count == 0 => {
                                cancel_signal_count = 1;
                                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                                if parser.active_tool.is_none() {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_off_worker(&kill_fn, pid).await;
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                } else {
                                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                                }
                            }
                            Some(()) = cancel_rx.recv() => {
                                cancel_signal_count += 1;
                                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                                if cancel_signal_count >= 2 || parser.active_tool.is_none() {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_off_worker(&kill_fn, pid).await;
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                } else if grace_deadline.is_none() {
                                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                                }
                            }
                            _ = async {
                                if let Some(ref mut g) = grace_deadline {
                                    g.as_mut().await;
                                }
                            }, if grace_deadline.is_some() => {
                                grace_deadline = None;
                                if !we_killed {
                                    we_killed = true;
                                    turn_tool_cancel.cancel();
                                    if let Some(ref mcp) = mcp_env {
                                        if let Some(ref tc) = mcp.tool_cancel {
                                            tc.cancel();
                                        }
                                    }
                                    kill_off_worker(&kill_fn, pid).await;
                                    reap_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                }
                            }
                        }
                    }

                    if let Some(handle) = thinking_poll_task.take() {
                        if let Ok((reader, seen, items)) = handle.await {
                            parser.restore_thinking_poll(reader, seen);
                            for item in items {
                                let _ = ev_tx.send(item);
                            }
                        } else {
                            parser.restore_thinking_poll(IncrementalTranscriptReader::new(), HashSet::new());
                        }
                    }
                    if timed_out {
                        live_pids.lock().expect("live_pids").remove(&pid);
                        break;
                    }
                    while let Ok(line) = stdout_lines.try_recv() {
                        let events = parser.feed_line(&line);
                        if let Some(ref cid) = parser.conversation_id {
                            current_conv = Some(cid.clone());
                            session_state.lock().expect("session_state").conversation_id = Some(cid.clone());
                        }
                        if parser.emitted_finished {
                            let final_thinking = parser.poll_thinking_async().await;
                            pending_rate_limit = None;
                            parser.rate_limited_message = None;
                            let mut final_thinking = Some(final_thinking);
                            for item in events {
                                if matches!(item, Ok(BackendEvent::Model(ModelEvent::Finished { .. }))) {
                                    if let Some(items) = final_thinking.take() {
                                        for t in items {
                                            let _ = ev_tx.send(t);
                                        }
                                    }
                                }
                                let _ = ev_tx.send(item);
                            }
                            if let Some(items) = final_thinking.take() {
                                for t in items {
                                    let _ = ev_tx.send(t);
                                }
                            }
                        } else if let Some(rl) = parser.rate_limited_message.take() {
                            pending_rate_limit = Some(rl);
                        } else {
                            for item in events {
                                let _ = ev_tx.send(item);
                            }
                        }
                    }

                    live_pids.lock().expect("live_pids").remove(&pid);
                    let (exit_code, stderr) = exit_info.unwrap_or((None, String::new()));
                    if we_killed && !parser.saw_result {
                        let mut g = session_state.lock().expect("session_state");
                        g.was_interrupted = true;
                        g.last_active_tool = parser.active_tool.clone().or(parser.last_active_tool.clone());
                    }

                    let tail_events = parser.finish_on_exit(exit_code, we_killed, &stderr);
                    if parser.emitted_finished {
                        pending_rate_limit = None;
                        parser.rate_limited_message = None;
                    } else if let Some(rl) = parser.rate_limited_message.take() {
                        pending_rate_limit = Some(rl);
                    }

                    if let Some(rl_msg) = (!parser.emitted_finished).then_some(pending_rate_limit).flatten() {
                        let bucket_id = bucket_for_model(&model_id);
                        let snap = usage_probe.query().await.ok();

                        let (exhausted, reset_time) = match &snap {
                            Some(s) => {
                                let b = s.bucket_for_model(&model_id);
                                (b.is_exhausted(), b.usable_again_at().map(str::to_owned))
                            }
                            None => (false, None),
                        };

                        // A tool step of this turn is ACTIVE or DONE, so side effects have happened:
                        // sending stdin_payload again would submit the task a second time and repeat them.
                        // Mark the turn interrupted instead; the prefix of the next one picks it up.
                        // Side effects already happened, so never replay the same payload;
                        // mark the turn interrupted and let the resume prefix continue it.
                        let had_side_effects = parser.had_tool_step || activity.generation() != host_generation;
                        if !exhausted
                            && !had_side_effects
                            && attempt < config.rate_limit_max_retries
                            && !we_killed
                            && !cancel.is_cancelled()
                        {
                            let shift = attempt.min(6) as u32;
                            let delay = config.rate_limit_initial_backoff.saturating_mul(1 << shift);
                            attempt += 1;
                            tokio::select! {
                                _ = tokio::time::sleep(delay) => continue,
                                _ = cancel.cancelled() => {
                                    if let Some(usage) = parser.rate_limited_summary.take() {
                                        let _ = ev_tx.send(Ok(parser.usage_event(usage, true)));
                                    }
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                    break;
                                }
                            }
                        }

                        let continuation_hint = if had_side_effects && !we_killed {
                            let mut g = session_state.lock().expect("session_state");
                            g.was_interrupted = true;
                            g.last_active_tool = parser.last_active_tool.clone().or(parser.active_tool.clone());
                            let tool = g.last_active_tool.clone().unwrap_or_else(|| "无".to_owned());
                            format!(
                                "；本回合已执行工具步骤（最后活跃工具 {tool}），未自动重放原任务，下一回合将按「上一回合被中断」续接"
                            )
                        } else {
                            String::new()
                        };

                        if let Some(usage) = parser.rate_limited_summary.take() {
                            let _ = ev_tx.send(Ok(parser.usage_event(usage, true)));
                        }
                        let _ = ev_tx.send(Err(ProviderError::RateLimited {
                            message: format!(
                                "RESOURCE_EXHAUSTED for {} (reset_time={:?}): {}{continuation_hint}",
                                bucket_id.as_str(),
                                reset_time,
                                rl_msg
                            ),
                            retry_after_ms: None,
                        }));
                        break;
                    }

                    for item in tail_events {
                        let _ = ev_tx.send(item);
                    }
                    break;
                }

                let mut turns = active_turns.lock().expect("active_turns");
                if turns.get(&session_id).is_some_and(|c| c.run_id == run_id) {
                    if retire_resident.as_ref().is_some_and(|retire| retire.load(std::sync::atomic::Ordering::Acquire))
                    {
                        kill_and_remove_resident(&resident_sessions, &session_id);
                    }
                    turns.remove(&session_id);
                }
                finished_flag.store(true, std::sync::atomic::Ordering::Release);
                done_notify.notify_waiters();
            });

            Ok(Box::pin(ChannelBackendStream { rx: ev_rx }) as BackendStream)
        })
    }
}
