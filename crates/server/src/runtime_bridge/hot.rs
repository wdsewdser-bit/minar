//! Single-writer Claude and native batch handoff. Only keeper-mode CLI entry points call these methods.
use super::*;
use harness_providers::claude_bridge::{ClaudeRunningBatch, PreparedClaudeBatch};
use harness_runtime::actor::ActorHandoff;
use serde::{Deserialize, Serialize};

pub const HOT_HANDOFF_VERSION: u32 = 3;
type Hot<T> = std::result::Result<T, String>;

#[derive(Serialize, Deserialize)]
struct Parked {
    actor: ActorHandoff,
    mcp: crate::agy_mcp::HotMcpSession,
    user: turns::HotUserEpilogue,
}
#[derive(Serialize, Deserialize)]
struct NativeParked {
    actor: ActorHandoff,
    live: TurnLiveState,
    user: turns::HotUserEpilogue,
}
pub(super) struct NativePrepared {
    actor: ActorHandoff,
    live: TurnLiveState,
    handle: SessionActorHandle,
    user: Arc<turns::UserEpilogue>,
}
pub(super) struct Prepared {
    actor: ActorHandoff,
    user: Arc<turns::UserEpilogue>,
    handle: SessionActorHandle,
    input: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
    batch: ClaudeRunningBatch,
    transport: PreparedClaudeBatch,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    deploy: u64,
    mcp_port: Option<u16>,
    turns: Vec<Parked>,
    native_turns: Vec<NativeParked>,
    keeper_tools: Option<KeeperToolHandoff>,
}
fn decode(bytes: &[u8]) -> Hot<Manifest> {
    let m: Manifest = serde_json::from_slice(bytes).map_err(|_| "invalid hot manifest")?;
    if m.version != HOT_HANDOFF_VERSION {
        return Err("incompatible hot manifest".into());
    }
    for turn in &m.turns {
        let actor = &turn.actor;
        let batch: ClaudeRunningBatch = serde_json::from_value(actor.backend["provider"].clone())
            .map_err(|_| "incompatible Claude parser manifest")?;
        let live = &actor.backend["live"];
        if batch.run_id != actor.run_id().as_str()
            || batch.session_id != actor.session_id.as_str()
            || batch.native_session_id().is_none()
            || live["step"] != actor.step_id().as_str()
            || live["run"] != batch.run_id
            || live["session"] != batch.session_id
            || actor.backend["deploy_id"] != m.deploy
            || m.mcp_port.is_none()
        {
            return Err("inconsistent Claude run/step manifest".into());
        }
    }
    if m.native_turns.iter().any(|t| !t.actor.is_native_boundary()
        || t.live.session_id != t.actor.session_id.as_str() || t.live.hot_persist_failed) {
        return Err("invalid native turn continuation".into());
    }
    Ok(m)
}
fn serr(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl RuntimeService {
    pub async fn hot_arm_session(&self, sid: &str, id: u64) -> Hot<()> {
        let bridge = self
            .registry
            .claude_bridge()
            .ok_or("Claude SDK unavailable")?;
        if let Some((_, run)) = bridge.hot_active_turns().into_iter().find(|(s, _)| s == sid) {
            *self.hot_deployer.lock().unwrap() = Some((id, sid.into()));
            if bridge.hot_control(sid, &run, "hot_arm", id, None).await.map_err(serr)?["armed"] != true {
                return Err("deploying turn cannot park at a top-level SDK hook".into());
            }
            return Ok(());
        }
        let handle = self.sessions.lock().unwrap().get(sid).map(|s| s.handle.clone())
            .ok_or("deploying turn has ended")?;
        if handle.hot_arm_native(id).await.map_err(serr)?.is_none() {
            return Err("deploying turn is not a supported native or Claude turn".into());
        }
        *self.hot_deployer.lock().unwrap() = Some((id, sid.into()));
        Ok(())
    }
    async fn hot_native_armed(&self, id: u64) -> Hot<Vec<(String, String)>> {
        let mut armed = Vec::new();
        for (sid, actor, _) in self.hot_sessions() {
            if let Some(run) = actor.hot_arm_native(id).await.map_err(serr)? {
                armed.push((sid, run.0));
            }
        }
        Ok(armed)
    }
    async fn hot_native_ready(&self, id: u64, armed: &[(String, String)]) -> Hot<Vec<(String, String)>> {
        let mut ready = Vec::new();
        for (sid, actor, _) in self.hot_sessions() {
            if let Some(pair) = armed.iter().find(|(s, _)| *s == sid) {
                if actor.hot_native_parked(id).await.map_err(serr)? {
                    ready.push(pair.clone());
                }
            }
        }
        Ok(ready)
    }
    fn hot_sessions(&self) -> Vec<(String, SessionActorHandle, Arc<SessionToolRunner>)> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(sid, st)| {
                (
                    sid.clone(),
                    st.handle.clone(),
                    st.session_tool_runner.clone(),
                )
            })
            .collect()
    }
    // A real browser process / running daemon cannot settle just because its owner is idle.
    fn persistent_hot_blocker(&self) -> Option<&'static str> {
        for (_, _, runner) in self.hot_sessions() {
            if runner.browser.local_process_active() {
                return Some("brain owns a running browser");
            }
            if runner.gateway.try_lock().is_ok_and(|g| {
                !g.daemons().keeper_owned() && g.daemon_list()
                    .iter()
                    .any(|d| matches!(d.state, harness_types::events::DaemonState::Running))
            }) {
                return Some("brain owns a running daemon");
            }
        }
        None
    }
    async fn transient_hot_blocker(&self, live: &[(String, String)]) -> Hot<Option<&'static str>> {
        if self.hot_user_epilogue_unsettled(live) {
            return Ok(Some("user turn finalization still settling"));
        }
        if !self.registry.subagent_runs.lock().unwrap().is_empty() {
            return Ok(Some("subagent job has not settled"));
        }
        if !self.registry.prefetch_controls.lock().unwrap().is_empty() {
            return Ok(Some("prefetch has not settled"));
        }
        for (sid, actor, runner) in self.hot_sessions() {
            if runner.jobs.list().iter().any(|j| !j.state.is_terminal())
                || runner.gateway.try_lock().is_err()
            {
                return Ok(Some("brain-owned job has not settled"));
            }
            let snapshot = actor.snapshot().await.map_err(serr)?;
            if snapshot.state != harness_runtime::actor::SessionActorState::Idle
                && !live.iter().any(|(s, _)| s == &sid)
            {
                return Ok(Some("non-switchable turn is running"));
            }
        }
        // Includes accepted inputs still preparing and completed turns still finalizing.
        if self
            .pending_submissions
            .lock()
            .unwrap()
            .iter()
            .any(|(s, count)| *count != 1 || !live.iter().any(|(sid, _)| sid == s))
        {
            return Ok(Some("accepted input or finalization still in progress"));
        }
        Ok(None)
    }

    pub async fn hot_fence_manifest(&self, id: u64, ingress: &crate::HotWriteGate) -> Hot<Vec<u8>> {
        let bridge = self
            .registry
            .claude_bridge()
            .ok_or("Claude SDK unavailable")?;
        {
            let _gate = self.update_gate.lock().await;
            self.hot_drain.store(true, Ordering::Release);
        }
        let native = self.hot_native_armed(id).await?;
        let pre = async {
            self.registry.cache_keepalive.hot_probes.close().await;
            loop {
                if let Some(b) = self.persistent_hot_blocker() {
                    return Err(b.into());
                }
                let mut live = bridge.hot_active_turns();
                live.extend(self.hot_native_ready(id, &native).await?);
                if self.transient_hot_blocker(&live).await?.is_none()
                {
                    return Ok::<(), String>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(120), pre)
            .await
            .map_err(|_| "pre-drain deadline; old brain is still serving")??;
        let rendezvous = async {
            ingress.close().await;
            let mut kept = Vec::new();
            let deployer = self.hot_deployer.lock().unwrap().clone();
            for (sid, run) in bridge.hot_active_turns() {
                if !deployer
                    .as_ref()
                    .is_some_and(|(d, s)| *d == id && s == &sid)
                    && bridge
                        .hot_control(&sid, &run, "hot_arm", id, None)
                        .await
                        .map_err(serr)?["armed"]
                        != true
                {
                    return Err("running Claude transport cannot park".into());
                }
                kept.push((sid, run));
            }
            for (sid, run) in &kept {
                bridge.hot_wait_parked(sid, run, id).await.map_err(serr)?;
            }
            for (sid, run) in &kept {
                bridge
                    .hot_control(sid, run, "hot_fence", id, None)
                    .await
                    .map_err(serr)?;
            }
            let mcp = self.registry.agy_mcp();
            mcp.hot_set_admission(false);
            if mcp.hot_requests_pending() != 0 {
                return Err("MCP callbacks have not settled".into());
            }
            if let Some(b) = self.persistent_hot_blocker() {
                return Err(b.into());
            }
            let native = self.hot_native_ready(id, &native).await?;
            let mut all = kept.clone();
            all.extend(native.iter().cloned());
            if let Some(b) = self.transient_hot_blocker(&all).await? {
                return Err(b.into());
            }
            let mut native_turns = Vec::new();
            let mut turns = Vec::new();
            for (sid, handle, _) in self.hot_sessions() {
                if kept.iter().any(|(s, _)| s == &sid) {
                    let actor = loop {
                        match handle.hot_snapshot(id).await {
                            Ok(Some(state)) => break state,
                            Ok(None) => return Err("parked actor ended before snapshot".into()),
                            Err(RuntimeError::SessionBusy) => {
                                tokio::time::sleep(Duration::from_millis(10)).await
                            }
                            Err(e) => return Err(serr(e)),
                        }
                    };
                    let saved = mcp.snapshot_hot_session(&sid).await?;
                    let user = self.hot_user_epilogue(&sid, actor.input_id())?;
                    turns.push(Parked {
                        actor,
                        mcp: saved,
                        user,
                    });
                } else if native.iter().any(|(s, _)| s == &sid) {
                    let actor = handle.hot_snapshot(id).await.map_err(serr)?
                        .filter(ActorHandoff::is_native_boundary)
                        .ok_or("native actor left its registered boundary")?;
                    let user = self.hot_user_epilogue(&sid, actor.input_id())?;
                    let live = self.registry.run_live_states.lock().unwrap()
                        .get(actor.run_id().as_str())
                        .map(|state| state.lock().unwrap().clone())
                        .filter(|state| !state.hot_persist_failed)
                        .ok_or("native run persistence did not settle")?;
                    native_turns.push(NativeParked { actor, live, user });
                } else if handle.hot_snapshot(id).await.map_err(serr)?.is_some() {
                    return Err("unregistered running actor".into());
                }
            }
            if turns.len() != kept.len() {
                return Err("child supervisor cannot be transferred in this release".into());
            }
            // Close CDP and join the daemon watchers before recording their last cursors.
            // Keep a local copy until old exit, for a standby refusal before detach.
            let keeper_tools = self.detach_keeper_tools()?;
            *self.hot_detached_tools.lock().unwrap() = keeper_tools.clone();
            self.store.flush().map_err(serr)?;
            serde_json::to_vec(&Manifest {
                version: HOT_HANDOFF_VERSION,
                deploy: id,
                mcp_port: mcp.hot_port(),
                turns,
                native_turns,
                keeper_tools,
            })
            .map_err(serr)
        };
        tokio::time::timeout(Duration::from_secs(20), rendezvous)
            .await
            .map_err(|_| "batch rendezvous deadline")?
    }

    pub async fn hot_abort(&self, id: u64, deployer: Option<&str>, line: &str) -> Hot<()> {
        let keeper_tools = self.hot_detached_tools.lock().unwrap().take();
        if let Some(tools) = keeper_tools {
            self.restore_keeper_tools_after_go(tools)?;
        }
        self.registry.agy_mcp().hot_set_admission(true);
        self.hot_resume_native(id, deployer, Some(line)).await?;
        for (_, handle, _) in self.hot_sessions() {
            let _ = handle.hot_release(id).await;
        }
        if let Some(bridge) = self.registry.claude_bridge() {
            for (sid, run) in bridge.hot_active_turns() {
                let line = deployer.filter(|d| *d == sid).map(|_| line);
                let _ = bridge
                    .hot_control(&sid, &run, "hot_release", id, line)
                    .await;
            }
        }
        self.registry.cache_keepalive.hot_probes.reopen();
        self.hot_drain.store(false, Ordering::Release);
        self.hot_deployer.lock().unwrap().take();
        for (_, _, runner) in self.hot_sessions() {
            runner.jobs.wake_notifications();
        }
        Ok(())
    }

    pub async fn hot_resume_native(&self, id: u64, deployer: Option<&str>, line: Option<&str>) -> Hot<()> {
        for (sid, handle, _) in self.hot_sessions() {
            let verdict = line.filter(|_| deployer == Some(sid.as_str())).map(str::to_owned);
            handle.hot_release_with_verdict(id, verdict).await.map_err(serr)?;
        }
        Ok(())
    }

    pub fn hot_validate_manifest(manifest: &[u8]) -> Hot<()> {
        decode(manifest).map(|_| ())
    }
    /// Probe and bind *all* retained transports, actor registrations, callbacks and original
    /// terminal supervisors before reporting READY. No reader or collector runs until GO.
    pub async fn hot_bind_manifest(&self, bytes: &[u8]) -> Hot<()> {
        self.hot_drain.store(true, Ordering::Release);
        let manifest = decode(bytes)?;
        if let Some(tools) = &manifest.keeper_tools {
            self.prepare_keeper_tools_before_go(tools)?;
        }
        self.registry.cache_keepalive.hot_probes.close().await;
        let mcp = self.registry.agy_mcp();
        if let Some(port) = manifest.mcp_port {
            mcp.bind_hot_listener(port)?;
        }
        let bridge = self
            .registry
            .claude_bridge()
            .ok_or("Claude SDK unavailable")?;
        let mut prepared = Vec::with_capacity(manifest.turns.len());
        for turn in manifest.turns {
            let actor = turn.actor;
            let sid = actor.session_id.as_str();
            let batch: ClaudeRunningBatch =
                serde_json::from_value(actor.backend["provider"].clone()).map_err(serr)?;
            let live = &actor.backend["live"];
            let _: TurnLiveState = serde_json::from_value(live["state"].clone()).map_err(serr)?;
            for v in [
                &live["provider"],
                &live["model"],
                &actor.backend["adapter"]["kind"],
            ] {
                if v.as_str().is_none() {
                    return Err("incomplete live Claude step manifest".into());
                }
            }
            let handle = self.ensure_session(sid).map_err(serr)?;
            if handle.snapshot().await.map_err(serr)?.state
                != harness_runtime::actor::SessionActorState::Idle
            {
                return Err("candidate session was not idle".into());
            }
            let transport = bridge.prepare_running_batch(sid).map_err(serr)?;
            let input = actor.new_input_control();
            let cancel = CancellationToken::new();
            let scope = turn
                .mcp
                .scoped_token()
                .map(|token| (token.to_string(), input.clone()));
            mcp.bind_bridge_turn(
                sid,
                actor.run_id().0.clone(),
                &cancel,
                transport.tool_cancel.clone(),
                scope,
            );
            mcp.restore_hot_session(sid, turn.mcp, self.store.clone(), self.dispatcher.clone())?;
            let user = self.restore_user_epilogue(sid, turn.user)?;
            prepared.push(Prepared {
                actor,
                handle,
                batch,
                transport,
                input,
                cancel,
                user,
            });
        }
        let mut native = Vec::with_capacity(manifest.native_turns.len());
        for turn in manifest.native_turns {
            let actor = turn.actor;
            let sid = actor.session_id.as_str();
            let handle = self.ensure_session(sid).map_err(serr)?;
            if handle.snapshot().await.map_err(serr)?.state != harness_runtime::actor::SessionActorState::Idle {
                return Err("candidate native session was not idle".into());
            }
            let user = self.restore_user_epilogue(sid, turn.user)?;
            native.push(NativePrepared { actor, live: turn.live, handle, user });
        }
        *self.hot_native_prepared.lock().unwrap() = Some((manifest.deploy, native));
        *self.hot_prepared.lock().unwrap() = Some((manifest.deploy, prepared));
        Ok(())
    }
    pub async fn hot_commit_detach(&self, id: u64, bytes: &[u8]) -> Hot<()> {
        let m = decode(bytes)?;
        if m.deploy != id {
            return Err("wrong deployment".into());
        }
        let bridge = self
            .registry
            .claude_bridge()
            .ok_or("Claude SDK unavailable")?;
        for turn in &m.turns {
            bridge
                .hot_preserve(turn.actor.session_id.as_str(), turn.actor.run_id().as_str())
                .map_err(serr)?;
        }
        let actors = m.turns.into_iter().map(|t| t.actor)
            .chain(m.native_turns.into_iter().map(|t| t.actor));
        for actor in actors {
            let handle = self
                .sessions
                .lock()
                .unwrap()
                .get(actor.session_id.as_str())
                .ok_or("actor disappeared")?
                .handle
                .clone();
            handle.hot_detach(id).await.map_err(serr)?;
        }
        self.registry.agy_mcp().release_hot_listener().await?;
        self.store.flush().map_err(serr)
    }
    pub async fn hot_attach_after_go(&self, bytes: &[u8]) -> Hot<()> {
        let manifest = decode(bytes)?;
        let (deploy, turns) = self
            .hot_prepared
            .lock()
            .unwrap()
            .take()
            .ok_or("candidate was not prepared")?;
        if deploy != manifest.deploy {
            return Err("wrong prepared release".into());
        }
        if let Some(tools) = manifest.keeper_tools {
            self.restore_keeper_tools_after_go(tools)?;
        }
        for turn in turns {
            self.attach_parked(turn).await?;
        }
        let (native_deploy, native) = self.hot_native_prepared.lock().unwrap().take()
            .ok_or("candidate native state was not prepared")?;
        if native_deploy != deploy {
            return Err("wrong prepared native release".into());
        }
        for turn in native {
            self.attach_native(deploy, turn).await?;
        }
        self.registry.agy_mcp().hot_set_admission(true);
        self.registry.cache_keepalive.hot_probes.reopen();
        self.hot_drain.store(false, Ordering::Release);
        self.resume_pending_inputs().map_err(serr)?;
        self.resume_pending_job_notifications().map_err(serr)?;
        for (_, _, runner) in self.hot_sessions() {
            runner.jobs.wake_notifications();
        }
        Ok(())
    }

    async fn attach_native(&self, deploy: u64, turn: NativePrepared) -> Hot<()> {
        let NativePrepared { actor, live, handle, user } = turn;
        let sid = actor.session_id.0.clone();
        let input = actor.new_input_control();
        let cancel = CancellationToken::new();
        if live.rev != 0 {
            self.dispatcher.set_live(LiveBlock {
                session_id: sid.clone(), message_id: live.message_id.clone(),
                rev: live.rev.to_string(), text: live.text.clone(), reasoning: live.reasoning.clone(),
            }).map_err(serr)?;
        }
        self.registry.run_live_states.lock().unwrap().insert(
            actor.run_id().0.clone(), Arc::new(Mutex::new(live)),
        );
        let pending = turns::PendingSubmission::new(self.pending_submissions.clone(), sid.clone());
        let reply = handle.hot_attach_native(deploy, actor, cancel, input).await.map_err(serr)?;
        let svc = self.clone();
        tokio::spawn(async move { svc.finish_user_reply(sid, handle, user, pending, reply).await; });
        Ok(())
    }

    async fn attach_parked(&self, turn: Prepared) -> Hot<()> {
        let Prepared {
            actor,
            handle,
            input,
            cancel,
            batch,
            transport,
            user,
        } = turn;
        let sid = actor.session_id.0.clone();
        let run = actor.run_id().0.clone();
        let mcp = self.registry.agy_mcp();
        let bridge = self
            .registry
            .claude_bridge()
            .ok_or("Claude SDK unavailable")?;
        let adapter = &actor.backend["adapter"];
        let live = &actor.backend["live"];
        // The native cancel token and callback scope have already been bound on the
        // candidate; rebinding here would erase the restored window and completed tools.
        let opts = ClaudeMcpSessionEnv {
            tool_activity: mcp.tool_activity(&sid),
            ..Default::default()
        };
        let stream = bridge
            .attach_running_batch(batch, transport, opts, cancel.clone())
            .await
            .map_err(serr)?;
        let bridge_cb = bridge.clone();
        let sid_cb = sid.clone();
        let inner: ModelStream = Box::pin(AgyModelStreamAdapter {
            inner: stream,
            dispatcher: self.dispatcher.clone(),
            session_id: sid.clone(),
            run_id: run.clone(),
            expected_resume_ref: adapter["expected"].as_str().map(str::to_owned),
            persisted_ref: adapter["persisted"].as_str().map(str::to_owned),
            warned_divergence: adapter["warned"] == true,
            checkpoints_committed: true,
            pending_context_ack: adapter["ack"].as_u64(),
            resume_ref_of: Arc::new(move |_| bridge_cb.claude_session_id(&sid_cb)),
            checkpoint_sink: Some(BackendCheckpointSink {
                store: self.store.clone(),
                session_id: sid.clone(),
                backend_kind: adapter["kind"]
                    .as_str()
                    .ok_or("missing backend kind")?
                    .into(),
            }),
        });
        let state: TurnLiveState = serde_json::from_value(live["state"].clone()).map_err(serr)?;
        let state = Arc::new(Mutex::new(state));
        self.registry
            .run_live_states
            .lock()
            .unwrap()
            .insert(run.clone(), state.clone());
        let stream: ModelStream = Box::pin(LiveBridgeStream {
            inner,
            dispatcher: self.dispatcher.clone(),
            session_id: sid.clone(),
            step_id: actor.step_id().0.clone(),
            run_id: run.clone(),
            live_state: state,
            provider_id: live["provider"].as_str().ok_or("missing route")?.into(),
            model_id: live["model"].as_str().ok_or("missing model")?.into(),
            context_window: live["window"].as_u64(),
            context_window_source: live["source"].as_str().map(str::to_owned),
            physical_window: live["physical"].as_u64(),
            clamped: live["clamped"] == true,
            has_context_snapshot: live["sampled"] == true,
            hot_durable: true,
            pending_event: None,
            stream_open: Arc::new(AtomicBool::new(true)),
        });
        let pending = turns::PendingSubmission::new(self.pending_submissions.clone(), sid.clone());
        let reply = handle
            .hot_attach(actor, stream, cancel, input)
            .await
            .map_err(serr)?;
        let svc = self.clone();
        tokio::spawn(async move {
            svc.finish_user_reply(sid, handle, user, pending, reply)
                .await;
        });
        Ok(())
    }
}
