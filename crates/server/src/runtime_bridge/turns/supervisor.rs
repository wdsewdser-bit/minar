//! The end of a user turn: whoever waits for the reply of the actor stores what follows from it. A hot switch hands
//! this duty to the next process.

use super::*;
use crate::prefetch_outcome::{ObservedRead, TurnObservations};
use serde::{Deserialize, Serialize};

/// Captured at preparation, not reloaded from possibly edited settings at the end of the turn.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime_bridge) struct UserEpilogue {
    pub(super) input_id: String,
    pub(super) features: HarnessFeatures,
    pub(super) prefetch_mode: String,
    pub(super) slices: Vec<harness_types::PrefetchedSlice>,
    pub(super) agent: Option<harness_runtime::prefetch::PrefetchAgentMeta>,
}

impl UserEpilogue {
    fn tracks_observations(&self) -> bool {
        !self.slices.is_empty() || self.agent.is_some()
    }
}

#[derive(Serialize, Deserialize)]
pub(in crate::runtime_bridge) struct HotUserEpilogue {
    user: UserEpilogue,
    // Raw observations, not a computed verdict: post-GO calls can still change the outcome.
    reads: Vec<ObservedRead>,
    tool_inputs: Vec<String>,
}

// Local drain diagnostics are not part of the transferable supervisor recipe.
pub(in crate::runtime_bridge) struct TrackedUserTurn {
    user: Arc<UserEpilogue>,
    waiting_for: &'static str,
}

const ACTOR_REPLY: &str = "actor_reply";

struct UserSupervisorGuard<'a>(&'a RuntimeService, (String, String));

impl UserSupervisorGuard<'_> {
    fn waiting_for(&self, stage: &'static str) {
        if let Some(turn) = self.0.hot_user_turns.lock().expect("hot supervisors").get_mut(&self.1) {
            turn.waiting_for = stage;
        }
    }
}

impl Drop for UserSupervisorGuard<'_> {
    fn drop(&mut self) {
        self.0.hot_user_turns.lock().expect("hot supervisors").remove(&self.1);
    }
}

impl RuntimeService {
    fn tracks_hot_user_turns(&self) -> bool {
        self.registry.bridge_mcp().hot_native_deployer().is_some()
            || self.registry.claude_bridge().is_some_and(|b| b.supports_hot_attach())
    }

    pub(super) fn track_user_epilogue(&self, sid: &str, user: &Arc<UserEpilogue>) {
        if self.tracks_hot_user_turns() {
            self.hot_user_turns.lock().expect("hot supervisors").insert(
                (sid.to_owned(), user.input_id.clone()),
                TrackedUserTurn { user: Arc::clone(user), waiting_for: ACTOR_REPLY },
            );
        }
    }

    // Registration spans admission, execution AND finalization. Only a single supervisor
    // awaiting the transferable actor can move. Never mistake a previous turn's terminal
    // writes for the new live run in the same session.
    pub(in crate::runtime_bridge) fn hot_user_blockers(&self, live: &[(String, String)]) -> Vec<String> {
        let users = self.hot_user_turns.lock().expect("hot supervisors");
        let mut counts = HashMap::new();
        for (sid, _) in users.keys() {
            *counts.entry(sid).or_insert(0usize) += 1;
        }
        let mut blockers = Vec::new();
        for ((sid, input), turn) in users.iter() {
            let supervisors = counts[sid];
            if supervisors == 1 && turn.waiting_for == ACTOR_REPLY && live.iter().any(|(s, _)| s == sid) {
                continue;
            }
            blockers.push(format!(
                "session_id={sid} input_id={input} supervisors={supervisors} waiting_for={}",
                turn.waiting_for
            ));
        }
        blockers.sort();
        blockers
    }

    #[cfg(test)]
    pub(in crate::runtime_bridge) fn hot_user_epilogue_unsettled(&self, live: &[(String, String)]) -> bool {
        !self.hot_user_blockers(live).is_empty()
    }

    fn turn_observations(&self, sid: &str) -> Option<TurnObservations> {
        self.sessions.lock().expect("sessions").get(sid).map(|s| s.observations.clone())
    }

    pub(in crate::runtime_bridge) fn hot_user_epilogue(
        &self,
        sid: &str,
        run_id: &str,
        input_id: Option<&str>,
    ) -> std::result::Result<HotUserEpilogue, String> {
        let unsupported = "active turn has no transferable user supervisor";
        let input = input_id.ok_or(unsupported)?;
        let tracked = self
            .hot_user_turns
            .lock()
            .expect("hot supervisors")
            .get(&(sid.to_owned(), input.to_owned()))
            .map(|turn| Arc::clone(&turn.user));
        let user = if let Some(user) = tracked {
            user
        } else {
            // Any wake from this session's own notification queue (job results, quota, deploy)
            // finishes through the same notification epilogue, so the next brain can adopt it.
            // Long-running sessions wake on background jobs constantly; refusing those turns
            // kept hot deploys from ever switching.
            let notification = input.strip_prefix("jinp_").ok_or(unsupported)?;
            let supported = self
                .store
                .read_with(|db| {
                    Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM job_notification WHERE id=?1 AND session_id=?2)",
                        (notification, sid),
                        |r| r.get::<_, bool>(0),
                    )?)
                })
                .map_err(|e| e.to_string())?;
            if !supported {
                return Err(unsupported.into());
            }
            let features = self
                .sessions
                .lock()
                .unwrap()
                .get(sid)
                .map(|session| session.features.lock().unwrap().clone())
                .ok_or(unsupported)?;
            Arc::new(UserEpilogue {
                input_id: input.to_owned(),
                features,
                prefetch_mode: "off".into(),
                slices: vec![],
                agent: None,
            })
        };
        let (reads, tool_inputs) = if user.tracks_observations() {
            self.turn_observations(sid).ok_or("missing parked session")?.at_fence(run_id)
        } else {
            (vec![], vec![])
        };
        Ok(HotUserEpilogue { user: (*user).clone(), reads, tool_inputs })
    }

    pub(in crate::runtime_bridge) fn restore_user_epilogue(
        &self,
        sid: &str,
        run_id: &str,
        saved: HotUserEpilogue,
    ) -> std::result::Result<Arc<UserEpilogue>, String> {
        if saved.user.tracks_observations() {
            let observations = self.turn_observations(sid).ok_or("missing adopted session")?;
            observations.adopt(run_id, saved.reads, saved.tool_inputs);
        }
        let user = Arc::new(saved.user);
        self.track_user_epilogue(sid, &user);
        Ok(user)
    }

    /// Waits for the end of a user turn and stores what follows from it. A turn that was started here and one that was
    /// taken over from another process both end here: nothing is prepared, requested or delivered a second time.
    pub(in crate::runtime_bridge) async fn finish_user_reply(
        &self,
        sid: String,
        handle: SessionActorHandle,
        user: Arc<UserEpilogue>,
        pending: PendingSubmission,
        reply: TurnReply,
    ) {
        let key = (sid.clone(), user.input_id.clone());
        let guard = self
            .hot_user_turns
            .lock()
            .expect("hot supervisors")
            .contains_key(&key)
            .then(|| UserSupervisorGuard(self, key));
        let waiting_for = |stage| {
            if let Some(guard) = &guard {
                guard.waiting_for(stage);
            }
        };
        let (dispatcher, store, registry) = (&self.dispatcher, &self.store, &self.registry);
        let outcome = match reply.await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(RuntimeError::ActorClosed)) | Err(_) => return, // recovery uses the durable claim/start barrier
            Ok(Err(error)) => return cancel_input(dispatcher, &sid, &user.input_id, &error),
        };
        let run = outcome.run_id.as_str().to_owned();

        waiting_for("context_snapshot");
        let quota = turn_quota::request_end_sample(registry, store, &sid, &run);
        self.note_context_usage(&sid, &handle, &outcome).await;
        let note = |kind, payload| observe_event(dispatcher, &sid, kind, None, payload, None, auth::now_ms());
        if let Some(harness_context::SquashOutcome::DegradeToHandoffOnly { warning }) = &outcome.squash_outcome {
            note("provider.warning", json!({"code":"SQUASH_HANDOFF_ONLY","message":warning}));
        }
        if registry.decision.config().prefetch_next {
            note("prefetch.turn_link", json!({"input_id":user.input_id,"run_id":run}));
        }
        if let Some(observations) = self.turn_observations(&sid).filter(|_| user.tracks_observations()) {
            waiting_for("prefetch_outcome");
            self.note_prefetch_outcome(&sid, &user, &outcome, observations.take(&run)).await;
        }

        waiting_for("terminal_commit");
        let Some(outcome) = self.store_outcome(&sid, &user, outcome, pending).await else { return };
        automation::TurnLifecycleHook::on_turn_finished(&registry.automation, store, &sid, &outcome);
        // A hot continuation is admitted only after the durable terminal event.
        // The actor can become idle before its server supervisor writes that event.
        let continues = |event: &PersistentEvent| match event {
            PersistentEvent::RunFinished { reason, .. } => reason == "hot_deploy_continued",
            _ => false,
        };
        if outcome.events.iter().any(continues) {
            if let Some(session) = self.sessions.lock().unwrap().get(&sid) {
                session.session_tool_runner.jobs.wake_notifications();
            }
        }
        waiting_for("auto_handoff");
        let quota_write = quota.map(|sample| sample.persist(store.clone(), sid.clone(), run.clone()));
        let (gate, input) = (self.session_gate(&sid), &user.input_id);
        consider_auto_handoff(registry, store, dispatcher, &gate, &self.rewinding, &sid, &run, input, &outcome).await;
        // Keep the managed drain barrier until the optional asynchronous write is done.
        if let Some(write) = quota_write.filter(|_| guard.is_some()) {
            waiting_for("quota_write");
            let _ = write.await;
        }
    }

    /// Stores how full the window is after the turn. A turn that was cut short has no count of its own: the last count
    /// that the provider reported is closer than an estimate.
    async fn note_context_usage(&self, sid: &str, handle: &SessionActorHandle, outcome: &harness_runtime::TurnOutcome) {
        let (Ok(context), Ok(snapshot)) = (handle.context_snapshot().await, handle.snapshot().await) else { return };
        let (provider, model) = (snapshot.active.provider_id.as_str(), &snapshot.active.model_id);
        let settled = outcome.status == RunStatus::Succeeded;
        let source = json!(context.window_usage_source).as_str().unwrap_or("local_estimated").to_owned();
        let reported = if !settled || source == "local_estimated" {
            context_usage::last_reported_usage(&self.store, sid, provider, model, None).ok().flatten()
        } else {
            None
        };
        let usage = |tokens, source| self.registry.context_usage_value(provider, model, tokens, source);
        let mut value = match reported {
            Some((tokens, at_ms)) => {
                let mut value = usage(tokens, "reported_canonical");
                value["observed_at_ms"] = json!(at_ms);
                value
            }
            None => usage(context.effective_window_tokens, &source),
        };
        value["settled"] = json!(settled);
        value["epoch_no"] = json!(context.epoch_no);
        let run = outcome.run_id.as_str();
        observe_event(&self.dispatcher, sid, "context.usage", Some(run), value, None, auth::now_ms());
    }

    /// Compares what the turn read with what the prefetch gave it. A prefetch that costs more than it saves is switched
    /// off.
    async fn note_prefetch_outcome(
        &self,
        sid: &str,
        user: &UserEpilogue,
        outcome: &harness_runtime::TurnOutcome,
        (reads, tool_inputs): (Vec<ObservedRead>, String),
    ) {
        let status = json!(outcome.status);
        let meta = crate::prefetch_outcome::PrefetchOutcomeMeta {
            prefetch_mode: user.prefetch_mode.clone(),
            subagent: user.agent.clone(),
        };
        write_prefetch_outcome_with_meta(
            &self.dispatcher,
            sid,
            &user.input_id,
            outcome.run_id.as_str(),
            status.as_str().unwrap_or_default(),
            &user.slices,
            &reads,
            crate::prefetch_outcome::TurnSignals { final_text: &outcome.assistant_text, tool_inputs: &tool_inputs },
            Some(&meta),
        );
        let (registry, sid, input_id) = (Arc::clone(&self.registry), sid.to_owned(), user.input_id.clone());
        let _ = tokio::task::spawn_blocking(move || registry.check_prefetch_auto_off(&sid, Some(&input_id))).await;
    }

    /// The outcome after its terminal event was stored, or None if that failed.
    async fn store_outcome(
        &self,
        sid: &str,
        user: &Arc<UserEpilogue>,
        mut outcome: harness_runtime::TurnOutcome,
        pending: PendingSubmission,
    ) -> Option<harness_runtime::TurnOutcome> {
        let (service, user, sid) = (self.clone(), Arc::clone(user), sid.to_owned());
        let stored = tokio::task::spawn_blocking(move || {
            let run = outcome.run_id.as_str().to_owned();
            let by_notification = user.input_id.starts_with("jinp_");
            let stored = finalize_turn_outcome(
                &service.dispatcher,
                &service.store,
                &service.registry,
                &sid,
                &run,
                &user.features,
                &mut outcome,
                pending,
                by_notification,
                None,
            );
            match stored {
                Ok(()) => Some(outcome),
                Err(error) => {
                    record_runtime_error(&service.dispatcher, &sid, Some(&run), "run.terminal", &error.to_string());
                    None
                }
            }
        });
        stored.await.ok().flatten()
    }
}

#[cfg(test)]
mod tests;
