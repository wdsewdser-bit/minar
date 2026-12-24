//! Single-writer Claude and native batch handoff. Only keeper-mode CLI entry points call these methods.
use super::backend_streams::{AdapterHandoff, LiveHandoff};
use super::*;
use harness_providers::chatgpt::session::HotPersistentState;
use harness_providers::claude_bridge::{ClaudeRunningBatch, PreparedClaudeBatch};
use harness_providers::keeper_http::{KeeperHttpClient, NativeStreamContext, NativeStreamHandoff};
use harness_runtime::actor::ActorHandoff;
use serde::{Deserialize, Serialize};

pub const HOT_HANDOFF_VERSION: u32 = 6;
type Hot<T> = std::result::Result<T, String>;
/// A Claude turn that has not reached a tool-batch boundary this long is cut mid-stream.
const STREAM_CUT_AFTER: Duration = Duration::from_secs(3);
const STREAM_CUT_RETRY: Duration = Duration::from_millis(250);

/// Why the old brain did not hand over its turns.
#[derive(Debug)]
pub enum HotDetachError {
    /// Found before the first change: this brain still owns every turn and `hot_abort` resumes them.
    Refused(String),
    /// Some turns may already be given up, so this brain cannot go on serving.
    Failed(String),
}

#[derive(Serialize, Deserialize)]
struct Parked {
    actor: ActorHandoff,
    mcp: crate::agy_mcp::HotMcpSession,
    supervisor: Supervisor,
}

// A private dispatch actor must finish the original child job/callback, not a user input.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Supervisor {
    User { user: turns::HotUserEpilogue },
    Child { child: subagent::api::HotChild },
}
enum PreparedSupervisor {
    User(Arc<turns::UserEpilogue>),
    Child(subagent::api::PreparedChild),
}
#[derive(Serialize, Deserialize)]
struct NativeParked {
    actor: ActorHandoff,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    persistent: Option<HotPersistentState>,
    live: TurnLiveState,
    // Exactly one of these owns the turn's terminal: a user input, or a private
    // background API subagent whose original job/notification must still complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<turns::HotUserEpilogue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child: Option<subagent::api::HotChild>,
}
/// What every parked turn needs to go on in this brain.
struct PreparedTurn {
    actor: ActorHandoff,
    handle: SessionActorHandle,
    supervisor: PreparedSupervisor,
    input: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
}
pub(super) struct NativePrepared {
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
pub(super) struct Prepared {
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

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    deploy: u64,
    mcp_port: Option<u16>,
    turns: Vec<Parked>,
    native_turns: Vec<NativeParked>,
    keeper_tools: Option<KeeperToolHandoff>,
    #[serde(default)]
    always_rules: BTreeSet<(String, String)>,
    #[serde(default)]
    scoped_rules: BTreeSet<(String, String, String, String)>,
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
            || matches!(&turn.supervisor, Supervisor::Child { child } if child.child_id != batch.session_id)
            || m.mcp_port.is_none()
        {
            return Err("inconsistent Claude run/step manifest".into());
        }
    }
    for t in &m.native_turns {
        let is_boundary = t.actor.is_native_boundary();
        let is_stream_fence = t.actor.is_native_stream_fence();
        if (!is_boundary && !is_stream_fence)
            || t.live.session_id != t.actor.session_id.as_str()
            || t.live.hot_persist_failed
            || t.actor.is_hot_persistent() != t.persistent.is_some()
            || (is_stream_fence && t.persistent.is_some())
            || t.user.is_some() == t.child.is_some()
            || t.child.as_ref().is_some_and(|c| c.child_id != t.actor.session_id.as_str())
        {
            return Err("invalid native turn continuation".into());
        }
        if is_stream_fence {
            let _: NativeStreamHandoff = serde_json::from_value(t.actor.backend["native"].clone())
                .map_err(|_| "incompatible native stream handoff manifest")?;
            let live = &t.actor.backend["live"];
            let _: LiveHandoff =
                serde_json::from_value(live.clone()).map_err(|_| "invalid native live stream manifest")?;
            if t.actor.backend["deploy_id"] != m.deploy
                || live["step"] != t.actor.step_id().as_str()
                || live["run"] != t.actor.run_id().as_str()
                || live["session"] != t.actor.session_id.as_str()
            {
                return Err("inconsistent native stream fence manifest".into());
            }
        }
    }
    validate_child_waits(&m.turns)?;
    Ok(m)
}

// A child may finish just after its foreground callback froze. Without the original
// supervisor the saved wait cannot be reattached on either release: refuse while the
// old owner still has its completed response, never strand the parent after detach.
fn validate_child_waits(turns: &[Parked]) -> Hot<()> {
    for turn in turns {
        for id in turn.mcp.hot_child_wait_ids()? {
            if !turns.iter().any(|other| {
                matches!(&other.supervisor,
                Supervisor::Child { child } if child.child_id == id
                    && child.parent_id == turn.actor.session_id.as_str())
            }) {
                return Err(
                    "foreground dispatch no longer has its transferable child; old brain is still serving".into()
                );
            }
        }
    }
    Ok(())
}

fn serr(e: impl std::fmt::Display) -> String {
    e.to_string()
}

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
    pub(super) fn hot_sessions(&self) -> Vec<(String, SessionActorHandle, Arc<SessionToolRunner>)> {
        let mut actors: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(sid, st)| (sid.clone(), st.handle.clone(), st.session_tool_runner.clone()))
            .collect();
        actors.extend(self.registry.hot_child_actors());
        actors
    }
    // A real browser process / running daemon cannot settle just because its owner is idle.
    fn persistent_hot_blocker(&self) -> Option<String> {
        for (sid, _, runner) in self.hot_sessions() {
            if runner.browser.local_process_active() {
                return Some(format!("brain owns a running browser: session_id={sid}"));
            }
            if runner.gateway.try_lock().is_ok_and(|g| {
                !g.daemons().keeper_owned()
                    && g.daemon_list().iter().any(|d| matches!(d.state, harness_types::events::DaemonState::Running))
            }) {
                return Some(format!("brain owns a running daemon: session_id={sid}"));
            }
        }
        None
    }

    /// Non-blocking snapshot of hot-deploy readiness and running background workload counts
    /// used by `system.health`.
    pub fn hot_deploy_health(&self) -> crate::system_health::RuntimeHealthSnapshot {
        let hot_draining = self.hot_drain.load(Ordering::Acquire);
        let mut blockers: Vec<String> = Vec::new();
        if let Some(persistent) = self.persistent_hot_blocker() {
            blockers.push(persistent);
        }
        if !self.registry.prefetch_controls.lock().unwrap().is_empty() {
            blockers.push("prefetch has not settled".to_owned());
        }
        let sessions = self.hot_sessions();
        let active_sessions = self.sessions.lock().unwrap().len();
        let running_subagents = self.registry.subagent_runs.lock().unwrap().len();
        let mut running_background_jobs = 0usize;
        let mut running_daemons = 0usize;
        for (sid, _, runner) in &sessions {
            running_background_jobs += runner
                .jobs
                .list()
                .iter()
                .filter(|j| matches!(j.state, harness_tools::JobState::Running | harness_tools::JobState::Queued))
                .count();
            for (job, kind) in runner.jobs.hot_job_blockers_except(&runner.keeper_programs(false)) {
                blockers.push(format!("brain-owned job running: session_id={sid} job_id={job} kind={}", kind.as_str()));
            }
            match runner.gateway.try_lock() {
                Ok(g) => {
                    running_daemons += g
                        .daemon_list()
                        .iter()
                        .filter(|d| matches!(d.state, harness_types::events::DaemonState::Running))
                        .count();
                }
                Err(_) => {
                    blockers.push(format!("tool gateway busy: session_id={sid}"));
                }
            }
        }
        let active_turns = self
            .store
            .read_with(|db| {
                let count: i64 = db.query_row(
                    "SELECT COUNT(*) FROM run WHERE state IN ('starting','running','gated','stopping')",
                    [],
                    |r| r.get(0),
                )?;
                Ok(usize::try_from(count).unwrap_or(0))
            })
            .unwrap_or_else(|_| self.pending_submissions.lock().unwrap().len());
        crate::system_health::RuntimeHealthSnapshot {
            hot_deploy_ready: !hot_draining && blockers.is_empty(),
            hot_draining,
            hot_deploy_blockers: blockers,
            running_background_jobs,
            running_daemons,
            running_subagents,
            active_turns,
            active_sessions,
            default_workspace_root: Some(self.workspaces_base_dir.clone()),
        }
    }
    pub(super) async fn transient_hot_blocker(&self, live: &[(String, String)]) -> Hot<Option<String>> {
        // A private actor and its owning dispatch supervisor must BOTH exist. In particular
        // an AGY child, a preparatory step or an idle lead finalizing member results stays
        // a blocker even if some other Claude session is already parked.
        let children = self.registry.hot_child_actors();
        // Subagents that own a hot-capable actor are parked and carried over like any other turn.
        // Only a child with no migratable owner (foreground, team member/lead/resident, or a Claude
        // transport that cannot re-attach) genuinely blocks, and the reason says so.
        let runs: Vec<String> = self.registry.subagent_runs.lock().unwrap().keys().cloned().collect();
        let mut stuck: Vec<String> = runs
            .iter()
            .filter(|sid| !children.iter().any(|(child, _, _)| child == *sid))
            .map(|sid| format!("session_id={sid} kind=subagent"))
            .collect();
        if !stuck.is_empty() {
            stuck.sort();
            return Ok(Some(format!("subagent cannot be hot-migrated: {}", blocker_detail(&stuck))));
        }
        let mut waiting: Vec<String> = runs
            .iter()
            .filter(|sid| !live.iter().any(|(active, _)| active == *sid))
            .map(|sid| format!("session_id={sid} kind=subagent"))
            .collect();
        if !waiting.is_empty() {
            waiting.sort();
            return Ok(Some(format!("subagent has not reached a step boundary: {}", blocker_detail(&waiting))));
        }
        if !self.registry.prefetch_controls.lock().unwrap().is_empty() {
            return Ok(Some("prefetch has not settled".to_owned()));
        }
        let sessions = self.hot_sessions();
        let mut owned = Vec::new();
        for (sid, _, runner) in &sessions {
            for (job, kind) in runner.jobs.hot_job_blockers_except(&runner.keeper_programs(false)) {
                owned.push(format!("session_id={sid} job_id={job} kind={}", kind.as_str()));
            }
            if runner.gateway.try_lock().is_err() {
                owned.push(format!("session_id={sid} gateway busy"));
            }
        }
        if !owned.is_empty() {
            return Ok(Some(format!("brain-owned job has not settled: {}", blocker_detail(&owned))));
        }
        for (sid, actor, _) in sessions {
            let snapshot = actor.snapshot().await.map_err(serr)?;
            if snapshot.state != harness_runtime::actor::SessionActorState::Idle && !live.iter().any(|(s, _)| s == &sid)
            {
                return Ok(Some(format!(
                    "non-switchable turn is running: session_id={sid} state={:?} provider_id={} model_id={} waiting_for=turn completion or transferable boundary",
                    snapshot.state, snapshot.active.provider_id, snapshot.active.model_id,
                )));
            }
        }
        // A tracked supervisor may spend the whole turn waiting for a non-transferable
        // provider. Report that actor above, rather than calling it finalization.
        let users = self.hot_user_blockers(live);
        if !users.is_empty() {
            return Ok(Some(format!("user turn supervisor still settling: {}", blocker_detail(&users))));
        }
        // Includes accepted inputs still preparing and completed turns still finalizing.
        // A synchronous dispatch also holds one PendingSubmission on its parent. Count
        // only supervisors that can be transferred; never mistake a queued input for one.
        let mut expected = HashMap::new();
        for (child, _, _) in children {
            if let Some(parent) = self.registry.hot_foreground_parent(&child) {
                *expected.entry(parent).or_insert(0usize) += 1;
            }
        }
        if self.pending_submissions.lock().unwrap().iter().any(|(s, count)| {
            *count != 1 + expected.get(s).copied().unwrap_or(0) || !live.iter().any(|(sid, _)| sid == s)
        }) {
            return Ok(Some("accepted input or finalization still in progress".to_owned()));
        }
        Ok(None)
    }

    fn request_keeper_pauses(&self) -> bool {
        let mut ready = true;
        for (_, _, runner) in self.hot_sessions() {
            ready &= runner.request_keeper_pause();
        }
        ready
    }

    pub async fn hot_fence_manifest(&self, id: u64, ingress: &crate::HotWriteGate) -> Hot<Vec<u8>> {
        self.hot_fence_with_deadline(id, ingress, Duration::from_secs(20)).await
    }

    pub(super) async fn hot_fence_with_deadline(
        &self,
        id: u64,
        ingress: &crate::HotWriteGate,
        deadline: Duration,
    ) -> Hot<Vec<u8>> {
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        // 执行体已退出的会话不会再回应，留着会让每次热部署都失败 / An exited actor never answers and would fail every switch.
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
        let mut last_blocker = "work is still running".to_owned();
        let pre = async {
            self.registry.cache_keepalive.hot_probes.close().await;
            loop {
                if let Some(b) = self.persistent_hot_blocker() {
                    return Err(b);
                }
                self.hot_native_arm_new(id, &mut native).await?;
                self.fence_active_native_streams(id, &native, &mut fenced_native_streams).await;
                let mut live = bridge.hot_active_turns();
                live.extend(self.hot_native_ready(id, &native).await?);
                match self.transient_hot_blocker(&live).await? {
                    Some(reason) => last_blocker = reason,
                    None => {
                        if self.request_keeper_pauses() {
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
            let mut kept = Vec::new();
            let deployer = self.hot_deployer.lock().unwrap().clone();
            for (sid, run) in bridge.hot_active_turns() {
                waiting = format!("arm session_id={sid} run_id={run}");
                if !deployer.as_ref().is_some_and(|(d, s)| *d == id && s == &sid)
                    && bridge.hot_control(&sid, &run, "hot_arm", id, None).await.map_err(serr)?["armed"] != true
                {
                    return Err("running Claude transport cannot park".into());
                }
                kept.push((sid, run));
            }
            let mcp = self.registry.agy_mcp();
            mcp.hot_begin_handoff(id);
            for (sid, run) in &kept {
                waiting = format!("park session_id={sid} run_id={run}");
                let parked = bridge.hot_wait_parked(sid, run, id);
                tokio::pin!(parked);
                let began = tokio::time::Instant::now();
                let mut last_cut = began;
                let (mut is_parked, mut stream_cut) = (false, false);
                loop {
                    // A turn cut mid-stream is only settled once tool calls admitted before the
                    // block have finished or frozen; later ones wait for GO via not_started.
                    if is_parked && (!stream_cut || mcp.hot_session_inflight(sid) == 0) {
                        break;
                    }
                    tokio::select! {
                        biased;
                        p = &mut parked, if !is_parked => { p.map_err(serr)?; is_parked = true; }
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {
                            // The hook was armed above. The SDK confirms every still-open tool
                            // is one of these *same* durable waits after the model stream ended.
                            // A leftover receipt that matches no open tool must not hide the stream cut.
                            let wait_parked = mcp.freeze_hot_waits(sid).await > 0
                                && bridge.hot_park_wait(sid, run, id, mcp.hot_wait_ids(sid)).await.map_err(serr)?;
                            if !wait_parked && !is_parked && !stream_cut
                                && began.elapsed() >= STREAM_CUT_AFTER
                                && last_cut.elapsed() >= STREAM_CUT_RETRY {
                                // Still inside one model stream with nothing open: hand the live
                                // stream to the new brain instead of waiting for a step boundary.
                                last_cut = tokio::time::Instant::now();
                                match bridge.hot_park_stream(sid, run, id).await {
                                    Ok(()) => {
                                        mcp.hot_block_session(sid);
                                        stream_cut = true;
                                    }
                                    Err(why) => waiting = format!("park session_id={sid} run_id={run} (stream not cut: {why})"),
                                }
                            }
                        }
                    }
                }
            }
            for (sid, run) in &kept {
                waiting = format!("fence session_id={sid} run_id={run}");
                bridge.hot_control(sid, run, "hot_fence", id, None).await.map_err(serr)?;
            }
            mcp.hot_set_admission(false);
            if mcp.hot_requests_pending() != 0 {
                return Err("MCP callbacks have not settled".into());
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
            while !self.request_keeper_pauses() {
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
            let keeper_tools = self.detach_keeper_tools()?;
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
            self.store.flush().map_err(serr)?;
            serde_json::to_vec(&Manifest {
                version: HOT_HANDOFF_VERSION,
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
            let mut blockers = vec![if waiting == "ingress drain" {
                format!("ingress drain: permits still held: {}", ingress.inflight_report(5))
            } else {
                waiting
            }];
            for (sid, _, runner) in self.hot_sessions() {
                for (job, kind) in runner.jobs.hot_job_blockers_except(&runner.keeper_programs(true)) {
                    blockers.push(format!("session_id={sid} job_id={job} kind={}", kind.as_str()));
                }
            }
            rendezvous_error(&blockers)
        })?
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
        let sessions = self.hot_sessions();
        for (_, _, runner) in &sessions {
            runner.jobs.resume_keeper_bash();
            runner.release_keeper_programs(false);
        }
        self.registry.agy_mcp().hot_set_admission(true);
        self.registry.hot_release_children();

        // Release is the same actor command for native arms and Claude fences.
        // Send it once per actor with the deployer's verdict. Never serialize
        // independent bridge RPC deadlines or wait on an actor to open its gate.
        let actors = futures_util::future::join_all(sessions.iter().map(|(sid, handle, _)| async move {
            let verdict = (deployer == Some(sid.as_str())).then(|| line.to_owned());
            // Stay inside the keeper's abort grace even for a wedged mailbox.
            tokio::time::timeout(Duration::from_secs(15), handle.hot_release_with_verdict(id, verdict))
                .await
                .map_err(|_| format!("release actor {sid}: deadline"))?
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
        let switched = line.is_some_and(|l| l.starts_with(&format!("[部署 {id}] 已切换到 ")));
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
            if let Err(error) = handle.hot_release_with_verdict(id, verdict).await {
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
        let parked = handle.hot_native_parked_run(id).await.map_err(serr)?;
        let Some(run) = parked.filter(|r| self.registry.chatgpt.is_persistent_run(r.as_str())) else {
            return Ok(false);
        };
        let run = run.as_str();
        let account = self.registry.chatgpt.persistent_account_key(run).ok_or("missing Persistent account")?;
        let notification = format!("deploy.continue:{run}");
        let cue =
            format!("[部署 {id}] 已切换。继续刚才未完成的任务，从上一步已提交的结果接着做；不要重跑已执行的工具。");
        let payload = json!({"job_id":notification,"job_kind":"deploy.continue","status":"ready",
            "summary":cue,"source_run":run,"account":account});
        self.store
            .enqueue_job_notification(&notification, sid, "deploy.continue", &payload.to_string(), auth::now_ms())
            .map_err(serr)?;
        // No committed finish means the queued cue is ineligible; the caller releases the run instead.
        handle.hot_finish_for_continue(id).await.map_err(serr)?;
        Ok(true)
    }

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
        let mcp = self.registry.agy_mcp();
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
        if self.registry.agy_mcp().hot_requests_pending() != 0 {
            return Err("MCP callbacks have not settled".into());
        }
        let bridge = self.registry.claude_bridge().ok_or("Claude SDK unavailable")?;
        for turn in &manifest.turns {
            let (sid, run) = (turn.actor.session_id.as_str(), turn.actor.run_id().as_str());
            // Parked since the fence, so anything but an immediate answer means the turn moved on.
            tokio::time::timeout(Duration::from_secs(1), bridge.hot_wait_parked(sid, run, id))
                .await
                .map_err(|_| format!("Claude turn left its boundary before commit: session_id={sid}"))?
                .map_err(serr)?;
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
        self.registry.agy_mcp().release_hot_listener().await?;
        self.store.flush().map_err(serr)?;
        for (_, _, runner) in self.hot_sessions() {
            runner.release_keeper_programs(true);
        }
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
        self.registry.agy_mcp().hot_set_admission(true);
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
        let mcp = self.registry.agy_mcp();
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
        // Same terminal budget check as the ordinary Claude provider stream. In
        // particular a child crossing its switch cap must remain paused, not succeeded.
        let stream: ModelStream = Box::pin(stream.map(move |event| {
            if matches!(event, Ok(ModelEvent::Finished { .. })) {
                if let Some(message) = mcp.hot_window_budget_error(&sid) {
                    return Err(ProviderError::Protocol { message });
                }
            }
            event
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
                if let Err(error) = self.recover_interrupted(Some(&sid), "热切换后无法接管，可重试") {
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

/// A stream that only says why a parked step cannot go on: its turn then ends like any other failed step.
fn lost_stream(error: &ProviderError) -> ModelStream {
    let message = format!("热切换后没能接上这个回合，可重试：{error}");
    Box::pin(futures_util::stream::iter([Err(ProviderError::Transport { message, retryable: false })]))
}

/// At most five entries, then a count of the rest, so a deploy reason stays one readable line.
fn blocker_detail(items: &[String]) -> String {
    let mut text = items.iter().take(5).cloned().collect::<Vec<_>>().join("; ");
    if items.len() > 5 {
        text.push_str(&format!("; (+{} more)", items.len() - 5));
    }
    text
}

fn rendezvous_error(items: &[String]) -> String {
    format!("batch rendezvous deadline; blockers: {}", blocker_detail(items))
}

#[cfg(test)]
#[path = "hot_tests.rs"]
mod tests;
