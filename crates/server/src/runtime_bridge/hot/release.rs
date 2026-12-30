//! The switch was given up: the old process goes on with the turns it had stopped.

use super::*;

impl RuntimeService {
    /// Let the commands that were frozen for a switch go on in this process. Until then nothing can end them.
    pub(in crate::runtime_bridge) fn resume_frozen_commands(&self) {
        for (_, _, runner) in self.hot_sessions() {
            runner.jobs.resume_keeper_bash();
            runner.release_keeper_programs(false);
        }
    }

    pub async fn hot_abort(&self, id: u64, deployer: Option<&str>, line: &str) -> Hot<()> {
        let mut errors = Vec::new();
        // Old RPC drivers must not resume against detached browser/daemon state.
        let keeper_tools = self.hot_detached_tools.lock().unwrap().take();
        if let Some(tools) = keeper_tools {
            if let Err(e) = self.restore_keeper_tools_after_go(tools, false).await {
                errors.push(format!("restore keeper tools: {e}"));
            }
        }
        self.resume_frozen_commands();
        self.registry.bridge_mcp().hot_set_admission(true);
        self.registry.hot_release_children();

        // Release is the same actor command for native arms and Claude fences.
        // Send it once per actor with the deployer's verdict. Never serialize
        // independent bridge RPC deadlines or wait on an actor to open its gate.
        let sessions = self.hot_sessions();
        let actors = futures_util::future::join_all(sessions.iter().map(|(sid, handle, _)| async move {
            let verdict = (deployer == Some(sid.as_str())).then(|| line.to_owned());
            // Stay inside the keeper's abort grace even for a wedged mailbox.
            tokio::time::timeout(Duration::from_secs(15), handle.hot_release_with_verdict(id, verdict))
                .await
                .map_err(|_| "deadline".to_owned())
                .and_then(|answer| self.unless_ended(sid, answer))
                .map(drop)
                .map_err(|e| format!("release actor {sid}: {e}"))
        }));
        let bridges = async {
            let Some(bridge) = self.registry.claude_bridge() else { return Vec::new() };
            // Include arms that never emitted hot_parked, even on a lost arm ACK.
            futures_util::future::join_all(bridge.hot_active_turns().into_iter().map(|(sid, run)| {
                let bridge = &bridge;
                async move {
                    let verdict = (deployer == Some(sid.as_str())).then_some(line);
                    bridge
                        .hot_control(&sid, &run, "hot_release", id, verdict)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("release bridge {sid}/{run}: {e}"))
                }
            }))
            .await
        };
        let native_streams = self.registry.native_stream_tracker.resume_all(id);
        let (actors, bridges, ()) = tokio::join!(actors, bridges, native_streams);
        errors.extend(actors.into_iter().chain(bridges).filter_map(|r| r.err()));
        self.registry.cache_keepalive.hot_probes.reopen();
        self.hot_drain.store(false, Ordering::Release);
        self.hot_drain_notify.notify_waiters();
        self.hot_deployer.lock().unwrap().take();
        for (_, _, runner) in self.hot_sessions() {
            runner.jobs.wake_notifications();
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub async fn hot_resume_native(&self, id: u64, deployer: Option<&str>, line: Option<&str>) -> Hot<()> {
        // The installed keeper already distinguishes success from recovery
        // in its verdict. Keep compatibility with that keeper's wire.
        // Older keepers write Chinese.
        let starts = [format!("[Deployment {id}] Switched to "), format!("[部署 {id}] 已切换到 ")];
        let switched = line.is_some_and(|l| starts.iter().any(|start| l.starts_with(start.as_str())));
        let mut errors = Vec::new();
        for (sid, handle, runner) in self.hot_sessions() {
            // One session that cannot go on must not leave the ones behind it parked for good.
            let mut continued = Ok(false);
            if switched {
                continued = self.hot_continue_persistent(id, &sid, &handle).await;
                if matches!(continued, Ok(true)) {
                    runner.jobs.wake_notifications();
                    continue;
                }
            }
            let verdict = line.filter(|_| continued.is_err() || deployer == Some(sid.as_str())).map(str::to_owned);
            if let Err(error) = continued {
                errors.push(format!("continue {sid}: {error}"));
            }
            if let Err(error) = self.unless_ended(&sid, handle.hot_release_with_verdict(id, verdict).await) {
                errors.push(format!("release {sid}: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Finish a parked Persistent run and queue its continuation; `false` means a plain release is due.
    async fn hot_continue_persistent(&self, id: u64, sid: &str, handle: &SessionActorHandle) -> Hot<bool> {
        let parked = self.unless_ended(sid, handle.hot_native_parked_run(id).await)?.flatten();
        let Some(run) = parked.filter(|r| self.registry.chatgpt.is_persistent_run(r.as_str())) else {
            return Ok(false);
        };
        let run = run.as_str();
        let account = self.registry.chatgpt.persistent_account_key(run).ok_or("missing Persistent account")?;
        let notification = format!("deploy.continue:{run}");
        let cue = format!(
            "[Deployment {id}] The switch is done. Go on with the unfinished task from the last committed result. \
             Do not repeat tools that have already run."
        );
        let payload = json!({"job_id":notification,"job_kind":"deploy.continue","status":"ready",
            "summary":cue,"source_run":run,"account":account});
        self.store
            .enqueue_job_notification(&notification, sid, "deploy.continue", &payload.to_string(), auth::now_ms())
            .map_err(serr)?;
        // No committed finish means the queued cue is ineligible; the caller releases the run instead.
        match handle.hot_finish_for_continue(id).await {
            Ok(()) => Ok(true),
            // An input queued up since the takeover. The run ends for it by itself, and the next one starts.
            Err(RuntimeError::SessionBusy) => Ok(false),
            Err(error) => Err(serr(error)),
        }
    }
}
