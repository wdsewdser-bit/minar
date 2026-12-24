//! The old process stops its turns and describes them for the next one.

use super::*;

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

    async fn hot_native_armed(&self, id: u64) -> Hot<Vec<(String, String)>> {
        let mut armed = Vec::new();
        self.hot_native_arm_new(id, &mut armed).await?;
        Ok(armed)
    }

    async fn hot_native_arm_new(&self, id: u64, armed: &mut Vec<(String, String)>) -> Hot<()> {
        for (sid, actor, _) in self.hot_sessions() {
            if armed.iter().any(|(s, _)| s == &sid) {
                continue;
            }
            if let Some(run) = actor.hot_arm_native(id).await.map_err(serr)? {
                armed.push((sid, run.0));
            }
        }
        Ok(())
    }

    async fn fence_active_native_streams(
        &self,
        id: u64,
        armed: &[(String, String)],
        fenced_streams: &mut std::collections::HashSet<String>,
    ) {
        for (sid, _) in armed {
            let Some((stream_id, _)) = self.registry.native_stream_tracker.active_stream_for(sid) else {
                continue;
            };
            if !fenced_streams.insert(stream_id.clone()) {
                continue;
            }
            match self.registry.native_stream_tracker.fence_session(sid, id).await {
                Ok(true) => {}
                Ok(false) | Err(_) => {
                    fenced_streams.remove(&stream_id);
                }
            }
        }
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

    pub async fn hot_fence_manifest(&self, id: u64, ingress: &crate::HotWriteGate) -> Hot<Vec<u8>> {
        self.hot_fence_with_deadline(id, ingress, Duration::from_secs(20)).await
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
        let mut native = self.hot_native_armed(id).await?;
        let mut fenced_native_streams = std::collections::HashSet::<String>::new();
        let mut hold = hold::ClaudeHold::new(self, Arc::clone(&bridge), id);
        let mut last_blocker = "work is still running".to_owned();
        let pre = async {
            self.registry.cache_keepalive.hot_probes.close().await;
            loop {
                if let Some(b) = self.persistent_hot_blocker() {
                    return Err(b);
                }
                self.hot_native_arm_new(id, &mut native).await?;
                self.fence_active_native_streams(id, &native, &mut fenced_native_streams).await;
                let all_held = self.hot_can_hold(&native).await? && hold.arm_all().await;
                let mut live = bridge.hot_active_turns();
                live.extend(self.hot_native_ready(id, &native).await?);
                match self.transient_hot_blocker(&live).await? {
                    Some(reason) => last_blocker = reason,
                    None if !all_held => {
                        last_blocker = match hold.blockers() {
                            arming if arming.is_empty() => "a running turn cannot be handed over".into(),
                            arming => blocker_detail(&arming),
                        }
                    }
                    None => {
                        if self.request_keeper_pauses(true) {
                            return Ok::<(), String>(());
                        }
                        last_blocker = "waiting for keeper run_code callback boundary".into();
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(120), pre)
            .await
            .map_err(|_| format!("pre-drain deadline: {last_blocker}; old brain is still serving"))??;
        let mut waiting = String::from("ingress drain");
        let rendezvous = async {
            ingress.close().await;
            waiting.clear();
            while !hold.arm_all().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mcp = self.registry.agy_mcp();
            mcp.hot_begin_handoff(id);
            let kept = hold.park_all().await;
            mcp.hot_set_admission(false);
            waiting = "MCP callbacks".into();
            while mcp.hot_requests_pending() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if let Some(b) = self.persistent_hot_blocker() {
                return Err(b);
            }
            self.hot_native_arm_new(id, &mut native).await?;
            self.fence_active_native_streams(id, &native, &mut fenced_native_streams).await;
            waiting = format!("native sessions={native:?}");
            let native = loop {
                let ready = self.hot_native_ready(id, &native).await?;
                let mut all_check = kept.clone();
                all_check.extend(ready.iter().cloned());
                if self.transient_hot_blocker(&all_check).await?.is_none() {
                    break ready;
                }
                self.hot_native_arm_new(id, &mut native).await?;
                self.fence_active_native_streams(id, &native, &mut fenced_native_streams).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            let mut all = kept.clone();
            all.extend(native.iter().cloned());
            waiting = format!("settlement sessions={all:?}");
            if let Some(b) = self.transient_hot_blocker(&all).await? {
                return Err(b);
            }
            // A previously admitted turn may have started another job while
            // ingress was closing. Freeze it before detaching shared services.
            waiting = "keeper run_code callbacks".into();
            while !self.request_keeper_pauses(false) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let mut native_turns = Vec::new();
            let mut turns = Vec::new();
            for (sid, handle, _) in self.hot_sessions() {
                waiting = format!("snapshot session_id={sid}");
                if kept.iter().any(|(s, _)| s == &sid) {
                    let actor = loop {
                        match handle.hot_snapshot(id).await {
                            Ok(Some(state)) => break state,
                            Ok(None) => return Err("parked actor ended before snapshot".into()),
                            Err(RuntimeError::SessionBusy) => tokio::time::sleep(Duration::from_millis(10)).await,
                            Err(e) => return Err(serr(e)),
                        }
                    };
                    let saved = mcp.snapshot_hot_session(&sid).await?;
                    let supervisor = match self.registry.hot_child_snapshot(&sid) {
                        Some(child) => Supervisor::Child { child },
                        None => Supervisor::User {
                            user: self.hot_user_epilogue(&sid, actor.run_id().as_str(), actor.input_id())?,
                        },
                    };
                    turns.push(Parked { actor, mcp: saved, supervisor });
                } else if native.iter().any(|(s, _)| s == &sid) {
                    let mut actor = loop {
                        match handle.hot_snapshot(id).await {
                            Ok(Some(state)) if state.is_native_boundary() || state.is_native_stream_fence() => {
                                break state;
                            }
                            Ok(_) => return Err("native actor left its registered boundary".into()),
                            Err(RuntimeError::SessionBusy) => {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            Err(e) => return Err(serr(e)),
                        }
                    };
                    let run = actor.run_id().as_str();
                    let persistent = if !actor.is_native_stream_fence() && self.registry.chatgpt.is_persistent_run(run)
                    {
                        let state = self
                            .registry
                            .chatgpt
                            .export_hot_persistent(run)
                            .ok_or("native Persistent account or budget changed before the fence")?;
                        actor.mark_hot_persistent();
                        Some(state)
                    } else {
                        None
                    };
                    let (user, child) = if self.registry.hot_child_actors().iter().any(|(c, _, _)| c == &sid) {
                        let child = self
                            .registry
                            .hot_child_snapshot(&sid)
                            .ok_or("native child supervisor stopped before the fence")?;
                        (None, Some(child))
                    } else {
                        (Some(self.hot_user_epilogue(&sid, actor.run_id().as_str(), actor.input_id())?), None)
                    };
                    let live = if actor.is_native_stream_fence() {
                        serde_json::from_value::<TurnLiveState>(actor.backend["live"]["state"].clone())
                            .ok()
                            .filter(|state| !state.hot_persist_failed)
                            .ok_or("native stream live persistence did not settle")?
                    } else {
                        self.registry
                            .run_live_states
                            .lock()
                            .unwrap()
                            .get(actor.run_id().as_str())
                            .map(|state| state.lock().unwrap().clone())
                            .filter(|state| !state.hot_persist_failed)
                            .ok_or("native run persistence did not settle")?
                    };
                    native_turns.push(NativeParked { actor, persistent, live, user, child });
                } else if handle.hot_snapshot(id).await.map_err(serr)?.is_some() {
                    return Err("unregistered running actor".into());
                }
            }
            if turns.len() != kept.len() {
                return Err("retained Claude run has no transferable actor and completion supervisor".into());
            }
            validate_child_waits(&turns)?;
            // Close CDP and join the daemon watchers before recording their last cursors.
            // Keep a local copy until old exit, for a standby refusal before detach.
            let mut keeper_tools = self.detach_keeper_tools()?;
            *self.hot_detached_tools.lock().unwrap() = keeper_tools.clone();
            // If a collector reached EOF just before the pause, its old brain still
            // owns the final receipt. Let it publish before flushing the store.
            waiting = "final job receipts".into();
            while self
                .hot_sessions()
                .iter()
                .any(|(_, _, runner)| runner.jobs.has_hot_job_blocker_except(&runner.keeper_programs(true)))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if let Some(tools) = &mut keeper_tools {
                tools.take_finished_calls(self);
            }
            self.store.flush().map_err(serr)?;
            let held = keeper_tools.as_ref().is_some_and(KeeperToolHandoff::holds_calls);
            serde_json::to_vec(&Manifest {
                version: if held { WITH_HELD_CALLS } else { HOT_HANDOFF_VERSION },
                deploy: id,
                mcp_port: mcp.hot_port(),
                turns,
                native_turns,
                keeper_tools,
                always_rules: self.permissions.hot_always_rules(),
                scoped_rules: self.permissions.hot_scoped_rules(),
            })
            .map_err(serr)
        };
        tokio::time::timeout(deadline, rendezvous).await.map_err(|_| {
            let mut blockers = hold.blockers();
            if waiting == "ingress drain" {
                blockers.push(format!("ingress drain: permits still held: {}", ingress.inflight_report(5)));
            } else if !waiting.is_empty() {
                blockers.push(waiting);
            }
            for (sid, _, runner) in self.hot_sessions() {
                for (job, kind) in runner.jobs.hot_job_blockers_except(&runner.keeper_programs(true)) {
                    blockers.push(format!("session_id={sid} job_id={job} kind={}", kind.as_str()));
                }
            }
            rendezvous_error(&blockers)
        })?
    }
}
