//! What keeps this process from handing its work over.

use super::*;
use crate::runtime_bridge::subagent::waiting_daemons::count_running;

/// At most five entries, then a count of the rest, so a deploy reason stays one readable line.
pub(super) fn blocker_detail(items: &[String]) -> String {
    let mut text = items.iter().take(5).cloned().collect::<Vec<_>>().join("; ");
    if items.len() > 5 {
        text.push_str(&format!("; (+{} more)", items.len() - 5));
    }
    text
}

pub(super) fn rendezvous_error(items: &[String]) -> String {
    format!("batch rendezvous deadline; blockers: {}", blocker_detail(items))
}

impl RuntimeService {
    // A real browser process / running daemon cannot settle just because its owner is idle.
    pub(in crate::runtime_bridge) fn persistent_hot_blocker(&self) -> Option<String> {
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
        let waiting = self.registry.waiting_daemons();
        let own = waiting.iter().find(|(_, daemons)| !daemons.keeper_owned() && count_running(daemons) > 0);
        own.map(|(sid, _)| format!("brain owns a running daemon: session_id={sid}"))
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
        let mut running_daemons: usize = self.registry.waiting_daemons().values().map(|own| count_running(own)).sum();
        for (sid, _, runner) in &sessions {
            running_background_jobs += runner
                .jobs
                .list()
                .iter()
                .filter(|j| matches!(j.state, harness_tools::JobState::Running | harness_tools::JobState::Queued))
                .count();
            for (job, kind) in runner.hot_job_blockers() {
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

    /// The children with a message on its way. Their input queue stays behind, so the message would be lost.
    pub(super) fn unread_child_messages(&self) -> Option<String> {
        let mut children = self.registry.child_messages.lock().unwrap().clone();
        children.sort();
        children.dedup();
        let children: Vec<_> = children.iter().map(|sid| format!("session_id={sid} kind=subagent")).collect();
        (!children.is_empty()).then(|| format!("subagent has not read a message yet: {}", blocker_detail(&children)))
    }

    pub(in crate::runtime_bridge) async fn transient_hot_blocker(
        &self,
        live: &[(String, String)],
    ) -> Hot<Option<String>> {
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
        if let Some(unread) = self.unread_child_messages() {
            return Ok(Some(unread));
        }
        if !self.registry.prefetch_controls.lock().unwrap().is_empty() {
            return Ok(Some("prefetch has not settled".to_owned()));
        }
        let sessions = self.hot_sessions();
        let mut owned = Vec::new();
        for (sid, _, runner) in &sessions {
            for (job, kind) in runner.hot_job_blockers() {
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
            let Some(snapshot) = self.unless_ended(&sid, actor.snapshot().await)? else {
                return Ok(Some(format!("subagent is writing its report: session_id={sid}")));
            };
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

    pub(super) fn request_keeper_pauses(&self, calls_open: bool) -> bool {
        let mut ready = true;
        for (_, _, runner) in self.hot_sessions() {
            ready &= runner.request_keeper_pause(calls_open);
        }
        ready
    }
}
