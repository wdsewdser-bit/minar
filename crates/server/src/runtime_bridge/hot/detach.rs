//! The old process gives its turns away. It checks everything first: after the first change it cannot go on serving.

use super::*;

impl RuntimeService {
    /// Give every parked turn up to the next brain. A refusal leaves this brain in charge of all of them.
    pub async fn hot_commit_detach(&self, id: u64, bytes: &[u8]) -> std::result::Result<(), HotDetachError> {
        let manifest = decode(bytes).map_err(HotDetachError::Refused)?;
        let handles: HashMap<_, _> = self.hot_sessions().into_iter().map(|(sid, handle, _)| (sid, handle)).collect();
        self.hot_check_detach(id, &manifest, &handles).await.map_err(HotDetachError::Refused)?;
        self.hot_detach_checked(id, manifest, &handles).await.map_err(HotDetachError::Failed)
    }

    /// Everything that can stop the handover, looked at without changing anything.
    async fn hot_check_detach(
        &self,
        id: u64,
        manifest: &Manifest,
        handles: &HashMap<String, SessionActorHandle>,
    ) -> Hot<()> {
        if manifest.deploy != id {
            return Err("wrong deployment".into());
        }
        if self.registry.bridge_mcp().hot_requests_pending() != 0 {
            return Err("MCP callbacks have not settled".into());
        }
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        for turn in &manifest.turns {
            let (sid, run) = (turn.actor.session_id.as_str(), turn.actor.run_id().as_str());
            if !bridge.hot_is_parked(sid, run, id) {
                return Err(format!("Claude turn left its boundary before commit: session_id={sid}"));
            }
        }
        let claude = manifest.turns.iter().map(|t| (&t.actor, matches!(t.supervisor, Supervisor::Child { .. })));
        let native = manifest.native_turns.iter().map(|t| (&t.actor, t.child.is_some()));
        for (actor, is_child) in claude.chain(native) {
            let sid = actor.session_id.as_str();
            if is_child && self.registry.hot_child_snapshot(sid).is_none() {
                return Err(format!("child supervisor stopped before commit: session_id={sid}"));
            }
            if actor.is_native_stream_fence() && !self.registry.native_stream_tracker.has_active_session(sid) {
                return Err(format!("native stream closed before commit: session_id={sid}"));
            }
            let handle = handles.get(sid).ok_or("actor disappeared")?;
            if handle.hot_native_parked_run(id).await.map_err(serr)?.as_ref() != Some(actor.run_id()) {
                return Err(format!("turn left its boundary before commit: session_id={sid}"));
            }
        }
        Ok(())
    }

    async fn hot_detach_checked(
        &self,
        id: u64,
        manifest: Manifest,
        handles: &HashMap<String, SessionActorHandle>,
    ) -> Hot<()> {
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        for turn in &manifest.turns {
            bridge.hot_preserve(turn.actor.session_id.as_str(), turn.actor.run_id().as_str()).map_err(serr)?;
        }
        // Detaching drops the old TurnReply; it is not a failed child or a reason
        // to close the keeper-owned process. Mark this before detaching any actor.
        for turn in &manifest.turns {
            if matches!(turn.supervisor, Supervisor::Child { .. }) {
                self.registry.hot_detach_child(turn.actor.session_id.as_str())?;
            }
        }
        for turn in &manifest.native_turns {
            if turn.actor.is_native_stream_fence() {
                self.registry.native_stream_tracker.preserve_session(turn.actor.session_id.as_str());
            }
            if turn.child.is_some() {
                self.registry.hot_detach_child(turn.actor.session_id.as_str())?;
            }
        }
        let native = manifest.native_turns.into_iter().map(|t| t.actor);
        for actor in manifest.turns.into_iter().map(|t| t.actor).chain(native) {
            handles.get(actor.session_id.as_str()).ok_or("actor disappeared")?.hot_detach(id).await.map_err(serr)?;
        }
        self.registry.bridge_mcp().release_hot_listener().await?;
        self.store.flush().map_err(serr)?;
        for (_, _, runner) in self.hot_sessions() {
            runner.release_keeper_programs(true);
        }
        Ok(())
    }
}
