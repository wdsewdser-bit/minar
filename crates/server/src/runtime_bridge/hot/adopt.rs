//! The new process takes over the turns that a manifest describes.

use super::*;

enum PreparedSupervisor {
    User(Arc<turns::UserEpilogue>),
    Child(subagent::api::PreparedChild),
}

/// What every parked turn needs to go on in this brain.
struct PreparedTurn {
    actor: ActorHandoff,
    handle: SessionActorHandle,
    supervisor: PreparedSupervisor,
    input: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
}

pub(in crate::runtime_bridge) struct NativePrepared {
    turn: PreparedTurn,
    step: NativeStep,
}

/// Where a native API turn was parked.
enum NativeStep {
    /// Between two steps: the actor sends its next request after the verdict.
    Boundary { live: TurnLiveState },
    /// Inside a response that the keeper goes on receiving.
    Stream { client: Arc<dyn KeeperHttpClient>, handoff: NativeStreamHandoff, live: LiveHandoff },
}

pub(in crate::runtime_bridge) struct Prepared {
    turn: PreparedTurn,
    bridge: Arc<ClaudeBridge>,
    batch: ClaudeRunningBatch,
    transport: PreparedClaudeBatch,
    adapter: AdapterHandoff,
    live: LiveHandoff,
}

/// How an adopted turn goes on.
enum Resume {
    Stream(ModelStream),
    /// The next request waits for the verdict of this deployment.
    NextStep(u64),
}

/// A stream that only says why a parked step cannot go on: its turn then ends like any other failed step.
fn lost_stream(error: &ProviderError) -> ModelStream {
    let message = format!("This turn could not be taken over after the hot switch; it can be tried again: {error}");
    Box::pin(futures_util::stream::iter([Err(ProviderError::Transport { message, retryable: false })]))
}

impl RuntimeService {
    pub fn hot_validate_manifest(manifest: &[u8]) -> Hot<()> {
        decode(manifest).map(|_| ())
    }

    /// Probe and bind *all* retained transports, actor registrations, callbacks and original
    /// terminal supervisors before reporting READY. No reader or collector runs until GO.
    pub async fn hot_bind_manifest(&self, bytes: &[u8]) -> Hot<()> {
        self.hot_drain.store(true, Ordering::Release);
        self.hot_drain_started.notify_waiters();
        let manifest = decode(bytes)?;
        // Cold startup primes this adapter synchronously before recovering inputs.
        // Do the same before binding hot actors: after GO they may dispatch before
        // check_all publishes the catalogue. Priming is local and does not probe,
        // and eagerly loads saved local vault accounts off Tokio workers so woken
        // background job turns never race an unloaded ChatGPT vault.
        if self.registry.get_provider("chatgpt").and_then(|entry| entry.provider).is_none() {
            self.registry.prime_chatgpt_route();
        }
        let _ = self.registry.chatgpt.local_account_ready().await;
        self.permissions.restore_hot_always_rules(manifest.always_rules);
        self.permissions.restore_hot_scoped_rules(manifest.scoped_rules);
        if let Some(tools) = &manifest.keeper_tools {
            self.prepare_keeper_tools_before_go(tools)?;
        }
        self.registry.cache_keepalive.hot_probes.close().await;
        let mcp = self.registry.bridge_mcp();
        if let Some(port) = manifest.mcp_port {
            mcp.bind_hot_listener(port)?;
        }
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        let mut prepared = Vec::with_capacity(manifest.turns.len());
        let mut pending_mcp = Vec::with_capacity(manifest.turns.len());
        // A lead owns its members' permission/dispatch context. Install a live parent
        // first (an idle root can be reconstructed from its persisted session); only then
        // construct its child. Do not create a regular user actor for a private session.
        let mut turns = manifest.turns;
        while !turns.is_empty() {
            let idx = turns
                .iter()
                .position(|turn| match &turn.supervisor {
                    Supervisor::User { .. } => true,
                    Supervisor::Child { child } => {
                        !turns.iter().any(|other| other.actor.session_id.as_str() == child.parent_id)
                    }
                })
                .ok_or("cannot prepare child before its owning supervisor")?;
            let turn = turns.swap_remove(idx);
            let actor = turn.actor;
            let sid = actor.session_id.as_str();
            let batch: ClaudeRunningBatch = serde_json::from_value(actor.backend["provider"].clone()).map_err(serr)?;
            let live: LiveHandoff = serde_json::from_value(actor.backend["live"].clone())
                .map_err(|_| "incomplete live Claude step manifest")?;
            let adapter: AdapterHandoff = serde_json::from_value(actor.backend["adapter"].clone())
                .map_err(|_| "incomplete live Claude step manifest")?;
            if adapter.kind.is_none() {
                return Err("incomplete live Claude step manifest".into());
            }
            let (handle, cancel, supervisor) = match turn.supervisor {
                Supervisor::User { user } => {
                    let handle = self.ensure_session(sid).map_err(serr)?;
                    let owner = self.restore_user_epilogue(sid, actor.run_id().as_str(), user)?;
                    (handle, CancellationToken::new(), PreparedSupervisor::User(owner))
                }
                Supervisor::Child { child } => {
                    let owner = self.hot_prepare_child(child)?;
                    (owner.handle.clone(), owner.cancel.clone(), PreparedSupervisor::Child(owner))
                }
            };
            if handle.snapshot().await.map_err(serr)?.state != harness_runtime::actor::SessionActorState::Idle {
                return Err("candidate session was not idle".into());
            }
            let transport = bridge.prepare_running_batch(sid).map_err(serr)?;
            let input = actor.new_input_control();
            let scope = turn.mcp.scoped_token().map(|token| (token.to_string(), input.clone()));
            mcp.bind_bridge_turn(sid, actor.run_id().0.clone(), &cancel, transport.tool_cancel.clone(), scope);
            // A parent's re-attachable foreground dispatch names the live child. Wait
            // until that child's owner is registered before validating any saved receipt.
            pending_mcp.push((sid.to_owned(), turn.mcp));
            let turn = PreparedTurn { actor, handle, supervisor, input, cancel };
            prepared.push(Prepared { turn, bridge: bridge.clone(), batch, transport, adapter, live });
        }
        for (sid, saved) in pending_mcp {
            mcp.restore_hot_session(&sid, saved, self.store.clone(), self.dispatcher.clone())?;
        }
        let mut native = Vec::with_capacity(manifest.native_turns.len());
        let mut native_turns = manifest.native_turns;
        while !native_turns.is_empty() {
            let idx = native_turns
                .iter()
                .position(|turn| match &turn.child {
                    None => true,
                    Some(child) => !native_turns.iter().any(|other| other.actor.session_id.as_str() == child.parent_id),
                })
                .ok_or("cannot prepare native child before its owning supervisor")?;
            let turn = native_turns.swap_remove(idx);
            let actor = turn.actor;
            let step = if actor.is_native_stream_fence() {
                NativeStep::Stream {
                    client: self.registry.keeper_http().ok_or("candidate lacks keeper HTTP stream client")?,
                    handoff: serde_json::from_value(actor.backend["native"].clone()).map_err(serr)?,
                    live: serde_json::from_value(actor.backend["live"].clone()).map_err(serr)?,
                }
            } else {
                NativeStep::Boundary { live: turn.live }
            };
            if let Some(state) = turn.persistent {
                if !self.registry.chatgpt.restore_hot_persistent(actor.run_id().as_str(), state).await {
                    return Err("cannot restore Persistent account before GO".into());
                }
            }
            let sid = actor.session_id.as_str();
            let (handle, supervisor) = match (turn.user, turn.child) {
                (_, Some(child)) => {
                    let owner = self.hot_prepare_child(child)?;
                    (owner.handle.clone(), PreparedSupervisor::Child(owner))
                }
                (Some(user), None) => {
                    let handle = self.ensure_session(sid).map_err(serr)?;
                    let owner = self.restore_user_epilogue(sid, actor.run_id().as_str(), user)?;
                    (handle, PreparedSupervisor::User(owner))
                }
                (None, None) => return Err("native turn has no completion supervisor".into()),
            };
            if handle.snapshot().await.map_err(serr)?.state != harness_runtime::actor::SessionActorState::Idle {
                return Err("candidate native session was not idle".into());
            }
            let input = actor.new_input_control();
            let turn = PreparedTurn { actor, handle, supervisor, input, cancel: CancellationToken::new() };
            native.push(NativePrepared { turn, step });
        }
        *self.hot_native_prepared.lock().unwrap() = Some((manifest.deploy, native));
        *self.hot_prepared.lock().unwrap() = Some((manifest.deploy, prepared));
        Ok(())
    }

    pub async fn hot_attach_after_go(&self, bytes: &[u8]) -> Hot<()> {
        let manifest = decode(bytes)?;
        let (deploy, turns) = self.hot_prepared.lock().unwrap().take().ok_or("candidate was not prepared")?;
        let (native_deploy, native) =
            self.hot_native_prepared.lock().unwrap().take().ok_or("candidate native state was not prepared")?;
        if deploy != manifest.deploy || native_deploy != deploy {
            return Err("wrong prepared release".into());
        }
        // The old brain is gone. An error from here on would end every turn, so each loss stays where it is.
        if let Some(tools) = manifest.keeper_tools {
            if let Err(error) = self.restore_keeper_tools_after_go(tools, true).await {
                eprintln!("Could not adopt every kept process after GO: {error}");
            }
        }
        for turn in turns {
            self.attach_parked(turn).await;
        }
        for turn in native {
            self.attach_native(deploy, turn).await;
        }
        self.registry.bridge_mcp().hot_set_admission(true);
        self.registry.cache_keepalive.hot_probes.reopen();
        self.hot_drain.store(false, Ordering::Release);
        self.hot_drain_notify.notify_waiters();
        // Restore only durable idle Claude baselines, never synthesize
        // registration-bound API wire/cache state. A keeper failure must
        // not turn a committed hot switch into a failed admission.
        if let Err(error) = self.resume_cache_keepers() {
            eprintln!("Could not restore idle cache keepers after GO: {error}");
        }
        if let Err(error) = self.resume_pending_inputs() {
            eprintln!("Could not resume the accepted inputs after GO: {error}");
        }
        if let Err(error) = self.resume_pending_job_notifications() {
            eprintln!("Could not resume the job notifications after GO: {error}");
        }
        for (_, _, runner) in self.hot_sessions() {
            runner.jobs.wake_notifications();
        }
        // A hot start skips the boot-time provider check so the switch is not held up; run it now.
        self.registry.start_initial_provider_checks();
        Ok(())
    }

    /// Call before the actor adopts the run, while no worker of this session can deliver yet.
    fn carry_notices(&self, actor: &ActorHandoff) -> job_notifications::CarriedNotices {
        self.sessions
            .lock()
            .expect("sessions")
            .get(actor.session_id.as_str())
            .map(|session| session._job_notifications.carry(actor.notification_ids()))
            .unwrap_or_default()
    }

    async fn attach_native(&self, deploy: u64, prepared: NativePrepared) {
        let NativePrepared { turn, step } = prepared;
        let run = turn.actor.run_id().0.clone();
        let resume = match step {
            NativeStep::Boundary { live } => {
                self.restore_live_block(&live);
                self.registry.run_live_states.lock().unwrap().insert(run, Arc::new(Mutex::new(live)));
                Resume::NextStep(deploy)
            }
            NativeStep::Stream { client, handoff, live } => {
                self.restore_live_block(&live.state);
                let sid = &turn.actor.session_id.0;
                let (provider, model) = live.route();
                let retries = provider_backend::make_retry_observer(
                    self.dispatcher.clone(),
                    sid.clone(),
                    run.clone(),
                    turn.actor.step_id().0.clone(),
                    provider.to_owned(),
                    model.to_owned(),
                );
                let ctx = NativeStreamContext {
                    session_id: sid.clone(),
                    run_id: run,
                    client,
                    tracker: Arc::clone(&self.registry.native_stream_tracker),
                    agy_gen_id: None,
                };
                // Attaching supersedes the old brain's attachment and clears its fence.
                let inner = match harness_providers::keeper_http::resume_keeper_model_stream(
                    ctx,
                    handoff,
                    Some(retries),
                    turn.cancel.clone(),
                )
                .await
                {
                    Ok(stream) => ready_deltas::model(stream),
                    Err(error) => lost_stream(&error),
                };
                Resume::Stream(self.resume_live_stream(live, inner))
            }
        };
        self.adopt(turn, resume).await;
    }

    async fn attach_parked(&self, prepared: Prepared) {
        let Prepared { turn, bridge, batch, transport, adapter, live } = prepared;
        let sid = turn.actor.session_id.0.clone();
        let mcp = self.registry.bridge_mcp();
        // The native cancel token and callback scope have already been bound on the
        // candidate; rebinding here would erase the restored window and completed tools.
        let opts = ClaudeMcpSessionEnv { tool_activity: mcp.tool_activity(&sid), ..Default::default() };
        let inner = match bridge.attach_running_batch(batch, transport, opts, turn.cancel.clone()).await {
            Ok(stream) => {
                let (bridge, resumed) = (bridge.clone(), sid.clone());
                BackendStreamAdapter {
                    inner: ready_deltas::backend(stream),
                    dispatcher: self.dispatcher.clone(),
                    session_id: sid.clone(),
                    run_id: turn.actor.run_id().0.clone(),
                    expected_resume_ref: adapter.expected,
                    persisted_ref: adapter.persisted,
                    warned_divergence: adapter.warned,
                    checkpoints_committed: true,
                    pending_context_ack: adapter.ack,
                    resume_ref_of: Arc::new(move |_| bridge.claude_session_id(&resumed)),
                    checkpoint_sink: adapter.kind.map(|backend_kind| BackendCheckpointSink {
                        store: self.store.clone(),
                        session_id: sid.clone(),
                        backend_kind,
                    }),
                }
                .into_stream()
            }
            Err(error) => {
                // The kept process still runs this query; the next turn needs a new one.
                bridge.close_session(&sid);
                lost_stream(&error)
            }
        };
        let stream = self.resume_live_stream(live, inner);
        // The same check at the end as in the ordinary Claude provider stream. In
        // particular a child crossing its switch cap must remain paused, not succeeded.
        let stream: ModelStream = Box::pin(stream.then(move |event| {
            let ended = matches!(event, Ok(ModelEvent::Finished { .. })).then(|| (mcp.clone(), sid.clone()));
            async move {
                if let Some((mcp, sid)) = ended {
                    if let Some(message) = mcp.hot_window_unfinished(&sid).await {
                        return Err(ProviderError::Protocol { message });
                    }
                }
                event
            }
        }));
        self.adopt(turn, Resume::Stream(stream)).await;
    }

    /// Show the unfinished text of an adopted turn again. The next delta repairs a failed write.
    fn restore_live_block(&self, live: &TurnLiveState) {
        if live.rev == 0 {
            return;
        }
        let shown = self.dispatcher.set_live(LiveBlock {
            session_id: live.session_id.clone(),
            message_id: live.message_id.clone(),
            rev: live.rev.to_string(),
            text: live.text.clone(),
            reasoning: live.reasoning.clone(),
            thinking_tokens: live.thinking_tokens,
            updated_at_ms: None,
        });
        if let Err(error) = shown {
            eprintln!("could not show the live text of {} after GO: {error}", live.session_id);
        }
    }

    /// Carry on with the live message of the parked step.
    fn resume_live_stream(&self, live: LiveHandoff, inner: ModelStream) -> ModelStream {
        let stream = live.resume(inner, self.dispatcher.clone());
        let (run, state) = stream.live();
        self.registry.run_live_states.lock().unwrap().insert(run, state);
        stream.into_stream()
    }

    /// Give an adopted turn to its actor and to the supervisor that reports its end.
    /// An actor that refuses it loses this one run, not the switch.
    async fn adopt(&self, turn: PreparedTurn, resume: Resume) {
        let PreparedTurn { actor, handle, supervisor, input, cancel } = turn;
        let (sid, run) = (actor.session_id.0.clone(), actor.run_id().0.clone());
        let pending = turns::PendingSubmission::new(self.pending_submissions.clone(), sid.clone());
        let carried = self.carry_notices(&actor);
        let attached = match resume {
            Resume::Stream(stream) => {
                let stream = match &supervisor {
                    PreparedSupervisor::User(_) => stream,
                    PreparedSupervisor::Child(child) => child.wrap_stream(stream, self.registry.clone()),
                };
                handle.hot_attach(actor, stream, cancel.clone(), input).await
            }
            Resume::NextStep(deploy) => handle.hot_attach_native(deploy, actor, cancel.clone(), input).await,
        };
        match (attached, supervisor) {
            (Ok(reply), PreparedSupervisor::User(user)) => {
                let (service, reply) = (self.clone(), carried.until(reply));
                tokio::spawn(async move { service.finish_user_reply(sid, handle, user, pending, reply).await });
            }
            (Ok(reply), PreparedSupervisor::Child(child)) => {
                self.hot_finish_child(child, pending, carried.until(reply));
            }
            (Err(error), supervisor) => {
                cancel.cancel();
                record_runtime_error(&self.dispatcher, &sid, Some(&run), "hot.attach", &error.to_string());
                if let Err(error) = self.recover_interrupted(
                    Some(&sid),
                    "The turn could not be taken over after the hot switch; it can be tried again",
                ) {
                    eprintln!("could not close the run {run} that its session refused after GO: {error}");
                }
                let (reply, refused) = oneshot::channel();
                match supervisor {
                    // The run is closed above; a closed reply only releases the claims of the turn.
                    PreparedSupervisor::User(user) => {
                        drop(reply);
                        self.finish_user_reply(sid, handle, user, pending, refused).await;
                    }
                    PreparedSupervisor::Child(child) => {
                        let _ = reply.send(Err(error));
                        self.hot_finish_child(child, pending, refused);
                    }
                }
            }
        }
    }
}
