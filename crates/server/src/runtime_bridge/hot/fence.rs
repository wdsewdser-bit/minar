//! The old process stops its turns and describes them for the next one.

use super::hold::ClaudeHold;
use super::*;
use std::collections::HashSet;

/// How long running work may take to come to a point where it can change hands.
const DRAIN_LIMIT: Duration = Duration::from_secs(120);
/// How long everything together may then stand still.
const RENDEZVOUS_LIMIT: Duration = Duration::from_secs(20);
/// The first thing the rendezvous waits for. When the time is up, the message names the writes that still run.
const INGRESS: &str = "ingress drain";

impl RuntimeService {
    pub async fn hot_arm_session(&self, sid: &str, id: u64) -> Hot<()> {
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        if let Some((_, run)) = bridge.hot_active_turns().into_iter().find(|(s, _)| s == sid) {
            // An RPC timeout does not mean the arm frame wasn't delivered. The
            // keeper won't send abort for a rejected initial arm.
            match bridge.hot_control(sid, &run, "hot_arm", id, None).await {
                Ok(reply) if reply["armed"] == true => {
                    *self.hot_deployer.lock().unwrap() = Some((id, sid.into()));
                }
                Ok(_) => return Err("deploying turn cannot park at a top-level SDK hook".into()),
                Err(error) => {
                    return match bridge.hot_control(sid, &run, "hot_release", id, None).await {
                        Ok(_) => Err(serr(error)),
                        Err(release) => Err(format!("{error}; release {sid}: {release}")),
                    };
                }
            }
            return Ok(());
        }
        let handle =
            self.sessions.lock().unwrap().get(sid).map(|s| s.handle.clone()).ok_or("deploying turn has ended")?;
        if handle.hot_arm_native(id).await.map_err(serr)?.is_none() {
            return Err("deploying turn is not a supported native or Claude turn".into());
        }
        *self.hot_deployer.lock().unwrap() = Some((id, sid.into()));
        Ok(())
    }

    pub async fn hot_fence_manifest(&self, id: u64, ingress: &crate::HotWriteGate) -> Hot<Vec<u8>> {
        self.hot_fence_with_deadline(id, ingress, RENDEZVOUS_LIMIT).await
    }

    pub(in crate::runtime_bridge) async fn hot_fence_with_deadline(
        &self,
        id: u64,
        ingress: &crate::HotWriteGate,
        deadline: Duration,
    ) -> Hot<Vec<u8>> {
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        // An exited actor never answers and would fail every switch.
        let service = self.clone();
        crate::blocking(move || {
            service.rebuild_exited_sessions();
            Ok(())
        })
        .await
        .map_err(serr)?;
        {
            let _gate = self.update_gate.lock().await;
            self.hot_drain.store(true, Ordering::Release);
            self.hot_drain_started.notify_waiters();
        }
        let mut fence = Fence::new(self, bridge, id);
        tokio::time::timeout(DRAIN_LIMIT, fence.drain())
            .await
            .map_err(|_| format!("pre-drain deadline: {}; old brain is still serving", fence.waiting))??;
        tokio::time::timeout(deadline, fence.rendezvous(ingress)).await.map_err(|_| fence.timeout_message(ingress))?
    }
}

/// One attempt to stop everything that runs and to write it down.
///
/// The drain waits while the turns go on. The rendezvous then holds everything at once, so it is short. An error at
/// any point gives the attempt up, and `hot_abort` lets the turns go on here.
struct Fence<'a> {
    service: &'a RuntimeService,
    deploy: u64,
    bridge: Arc<ClaudeBridge>,
    hold: ClaudeHold,
    /// Session and run of the armed turns that this process drives itself.
    native: Vec<(String, String)>,
    /// Provider streams that were cut for the switch.
    cut_streams: HashSet<String>,
    /// What the current step waits for, for the message when the time is up.
    waiting: String,
}

impl<'a> Fence<'a> {
    fn new(service: &'a RuntimeService, bridge: Arc<ClaudeBridge>, deploy: u64) -> Self {
        Self {
            service,
            deploy,
            hold: ClaudeHold::new(service, Arc::clone(&bridge), deploy),
            bridge,
            native: Vec::new(),
            cut_streams: HashSet::new(),
            waiting: "work is still running".into(),
        }
    }

    /// Wait until nothing runs any more that cannot change hands.
    async fn drain(&mut self) -> Hot<()> {
        let service = self.service;
        // First of all: a child that is held at a step boundary reads nothing.
        while let Some(unread) = service.unread_child_messages() {
            self.waiting = unread;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Before the probes, which may take a while: no native turn begins another step in that time.
        self.arm_native().await?;
        service.registry.cache_keepalive.hot_probes.close().await;
        loop {
            if let Some(blocker) = service.persistent_hot_blocker() {
                return Err(blocker);
            }
            self.arm_native().await?;
            self.cut_native_streams().await;
            let all_held = service.hot_can_hold(&self.native).await? && self.hold.arm_all().await;
            let mut live = self.bridge.hot_active_turns();
            live.extend(self.native_ready().await?);
            self.waiting = match service.transient_hot_blocker(&live).await? {
                Some(reason) => reason,
                None if !all_held => match self.hold.blockers() {
                    arming if arming.is_empty() => "a running turn cannot be handed over".into(),
                    arming => blocker_detail(&arming),
                },
                None if service.request_keeper_pauses(true) => return Ok(()),
                None => "waiting for keeper run_code callback boundary".into(),
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Stop everything, then describe it.
    async fn rendezvous(&mut self, ingress: &crate::HotWriteGate) -> Hot<Vec<u8>> {
        self.waiting = INGRESS.into();
        ingress.close().await;
        self.waiting.clear();
        let kept = self.park_claude().await;
        let native = self.settle_native(&kept).await?;
        self.freeze_scripts().await;
        let (turns, native_turns) = self.describe_turns(&kept, &native).await?;
        let keeper_tools = self.detach_tools().await?;
        let service = self.service;
        service.store.flush().map_err(serr)?;
        let held = keeper_tools.as_ref().is_some_and(KeeperToolHandoff::holds_calls);
        serde_json::to_vec(&Manifest {
            version: if held { WITH_HELD_CALLS } else { HOT_HANDOFF_VERSION },
            deploy: self.deploy,
            mcp_port: service.registry.bridge_mcp().hot_port(),
            turns,
            native_turns,
            keeper_tools,
            always_rules: service.permissions.hot_always_rules(),
            scoped_rules: service.permissions.hot_scoped_rules(),
        })
        .map_err(serr)
    }

    /// Arm the native turns that are not armed yet.
    async fn arm_native(&mut self) -> Hot<()> {
        for (sid, actor, _) in self.service.hot_sessions() {
            if self.native.iter().any(|(armed, _)| *armed == sid) {
                continue;
            }
            if let Some(Some(run)) = self.service.unless_ended(&sid, actor.hot_arm_native(self.deploy).await)? {
                self.native.push((sid, run.0));
            }
        }
        Ok(())
    }

    /// Cut the provider streams of the armed native turns. One that cannot be cut now is tried again next time.
    async fn cut_native_streams(&mut self) {
        let tracker = &self.service.registry.native_stream_tracker;
        for (sid, _) in &self.native {
            let Some((stream, _)) = tracker.active_stream_for(sid) else { continue };
            if !self.cut_streams.contains(&stream) && matches!(tracker.fence_session(sid, self.deploy).await, Ok(true))
            {
                self.cut_streams.insert(stream);
            }
        }
    }

    /// The armed native turns that stand at their boundary now.
    async fn native_ready(&self) -> Hot<Vec<(String, String)>> {
        let mut ready = Vec::new();
        for (sid, actor, _) in self.service.hot_sessions() {
            let Some(turn) = self.native.iter().find(|(armed, _)| *armed == sid) else { continue };
            if self.service.unless_ended(&sid, actor.hot_native_parked(self.deploy).await)? == Some(true) {
                ready.push(turn.clone());
            }
        }
        Ok(ready)
    }

    /// Stop every Claude turn where it stands and close the door for its tool calls.
    /// Returns the turns that did not end by themselves before that.
    async fn park_claude(&mut self) -> Vec<(String, String)> {
        while !self.hold.arm_all().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mcp = self.service.registry.bridge_mcp();
        mcp.hot_begin_handoff(self.deploy);
        let kept = self.hold.park_all().await;
        mcp.hot_set_admission(false);
        self.waiting = "MCP callbacks".into();
        while mcp.hot_requests_pending() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        kept
    }

    /// Wait until the native turns stand still too, and nothing else runs. Returns those native turns.
    async fn settle_native(&mut self, kept: &[(String, String)]) -> Hot<Vec<(String, String)>> {
        if let Some(blocker) = self.service.persistent_hot_blocker() {
            return Err(blocker);
        }
        loop {
            self.arm_native().await?;
            self.cut_native_streams().await;
            let ready = self.native_ready().await?;
            match self.service.transient_hot_blocker(&[kept, ready.as_slice()].concat()).await? {
                Some(reason) => self.waiting = reason,
                None => return Ok(ready),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Stop the scripts between two of their calls. A turn that was let in before the door closed may have started
    /// another one since the drain.
    async fn freeze_scripts(&mut self) {
        self.waiting = "keeper run_code callbacks".into();
        while !self.service.request_keeper_pauses(false) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Describe every stopped turn. A turn that runs without being stopped fails the attempt.
    async fn describe_turns(
        &mut self,
        kept: &[(String, String)],
        native: &[(String, String)],
    ) -> Hot<(Vec<Parked>, Vec<NativeParked>)> {
        let mut turns = Vec::new();
        let mut native_turns = Vec::new();
        for (sid, handle, _) in self.service.hot_sessions() {
            self.waiting = format!("snapshot session_id={sid}");
            if kept.iter().any(|(s, _)| *s == sid) {
                turns.push(self.describe_claude(&sid, &handle).await?);
            } else if native.iter().any(|(s, _)| *s == sid) {
                native_turns.push(self.describe_native(&sid, &handle).await?);
            } else if handle.hot_snapshot(self.deploy).await.map_err(serr)?.is_some() {
                return Err("unregistered running actor".into());
            }
        }
        if turns.len() != kept.len() {
            return Err("retained Claude run has no transferable actor and completion supervisor".into());
        }
        validate_child_waits(&turns)?;
        Ok((turns, native_turns))
    }

    async fn describe_claude(&self, sid: &str, handle: &SessionActorHandle) -> Hot<Parked> {
        let service = self.service;
        let actor = self.actor_state(handle).await?.ok_or("parked actor ended before snapshot")?;
        let mcp = service.registry.bridge_mcp().snapshot_hot_session(sid).await?;
        let supervisor = match service.registry.hot_child_snapshot(sid) {
            Some(child) => Supervisor::Child { child },
            None => {
                Supervisor::User { user: service.hot_user_epilogue(sid, actor.run_id().as_str(), actor.input_id())? }
            }
        };
        Ok(Parked { actor, mcp, supervisor })
    }

    async fn describe_native(&self, sid: &str, handle: &SessionActorHandle) -> Hot<NativeParked> {
        let registry = &self.service.registry;
        let mut actor = self
            .actor_state(handle)
            .await?
            .filter(|state| state.is_native_boundary() || state.is_native_stream_fence())
            .ok_or("native actor left its registered boundary")?;
        let run = actor.run_id().as_str().to_owned();
        let mid_stream = actor.is_native_stream_fence();
        let persistent = if !mid_stream && registry.chatgpt.is_persistent_run(&run) {
            let state = registry.chatgpt.export_hot_persistent(&run);
            let state = state.ok_or("native Persistent account or budget changed before the fence")?;
            actor.mark_hot_persistent();
            Some(state)
        } else {
            None
        };
        let (user, child) = if registry.hot_child_actors().iter().any(|(child, _, _)| child == sid) {
            let child = registry.hot_child_snapshot(sid);
            (None, Some(child.ok_or("native child supervisor stopped before the fence")?))
        } else {
            (Some(self.service.hot_user_epilogue(sid, &run, actor.input_id())?), None)
        };
        let live = if mid_stream {
            serde_json::from_value::<TurnLiveState>(actor.backend["live"]["state"].clone())
                .ok()
                .filter(|state| !state.hot_persist_failed)
                .ok_or("native stream live persistence did not settle")?
        } else {
            let live = registry.run_live_states.lock().unwrap().get(&run).map(|state| state.lock().unwrap().clone());
            live.filter(|state| !state.hot_persist_failed).ok_or("native run persistence did not settle")?
        };
        Ok(NativeParked { actor, persistent, live, user, child })
    }

    /// The state of a stopped actor, as soon as it is not busy with something else.
    async fn actor_state(&self, handle: &SessionActorHandle) -> Hot<Option<ActorHandoff>> {
        loop {
            match handle.hot_snapshot(self.deploy).await {
                Err(RuntimeError::SessionBusy) => tokio::time::sleep(Duration::from_millis(10)).await,
                state => return state.map_err(serr),
            }
        }
    }

    /// Give up the processes that the keeper owns, and describe them.
    async fn detach_tools(&mut self) -> Hot<Option<KeeperToolHandoff>> {
        let service = self.service;
        // Close CDP and join the daemon watchers before recording their last cursors.
        // Keep a local copy until old exit, for a standby refusal before detach.
        let mut tools = service.detach_keeper_tools()?;
        *service.hot_detached_tools.lock().unwrap() = tools.clone();
        // If a collector reached EOF just before the pause, its old brain still
        // owns the final receipt. Let it publish before flushing the store.
        self.waiting = "final job receipts".into();
        while service
            .hot_sessions()
            .iter()
            .any(|(_, _, runner)| runner.jobs.has_hot_job_blocker_except(&runner.keeper_programs(true)))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if let Some(tools) = &mut tools {
            tools.take_finished_calls(service);
        }
        Ok(tools)
    }

    /// Everything that was still in the way when the time was up.
    fn timeout_message(&self, ingress: &crate::HotWriteGate) -> String {
        let mut blockers = self.hold.blockers();
        if self.waiting == INGRESS {
            blockers.push(format!("{INGRESS}: permits still held: {}", ingress.inflight_report(5)));
        } else if !self.waiting.is_empty() {
            blockers.push(self.waiting.clone());
        }
        for (sid, _, runner) in self.service.hot_sessions() {
            for (job, kind) in runner.jobs.hot_job_blockers_except(&runner.keeper_programs(true)) {
                blockers.push(format!("session_id={sid} job_id={job} kind={}", kind.as_str()));
            }
        }
        rendezvous_error(&blockers)
    }
}
