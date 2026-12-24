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
        self.registry.agy_mcp().hot_native_deployer().is_some()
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

    /// Both normal admission and AttachRunningStep feed this same terminal supervisor.
    /// It does not re-run preparation, register a second request, or deliver two receipts.
    pub(in crate::runtime_bridge) async fn finish_user_reply(
        &self,
        sid: String,
        handle: SessionActorHandle,
        user: Arc<UserEpilogue>,
        pending: PendingSubmission,
        reply_rx: oneshot::Receiver<std::result::Result<harness_runtime::TurnOutcome, RuntimeError>>,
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
        let (dispatcher, store, registry) = (self.dispatcher.clone(), self.store.clone(), self.registry.clone());
        let inp_id = user.input_id.clone();
        let mut outcome = match reply_rx.await {
            Ok(Ok(o)) => o,
            Ok(Err(RuntimeError::ActorClosed)) | Err(_) => return, // recovery uses the durable claim/start barrier
            Ok(Err(err)) => {
                append_observed_event(
                    &dispatcher,
                    &sid,
                    "input.cancelled",
                    None,
                    json!({"input_id": inp_id, "reason": err.to_string()}),
                    None,
                    auth::now_ms(),
                );
                return;
            }
        };

        waiting_for("context_snapshot");
        let quota = turn_quota::request_end_sample(&registry, &store, &sid, outcome.run_id.as_str());
        if let (Ok(ctx), Ok(snap)) = (handle.context_snapshot().await, handle.snapshot().await) {
            let source = serde_json::to_value(ctx.window_usage_source)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "local_estimated".into());
            let provider = snap.active.provider_id.as_str();
            let model = &snap.active.model_id;
            let reported = if outcome.status != RunStatus::Succeeded || source == "local_estimated" {
                context_usage::last_reported_usage(&store, &sid, provider, model, None).ok().flatten()
            } else {
                None
            };
            let mut value = if let Some((tokens, at_ms)) = reported {
                let mut value = registry.context_usage_value(provider, model, tokens, "reported_canonical");
                value["observed_at_ms"] = json!(at_ms);
                value
            } else {
                registry.context_usage_value(provider, model, ctx.effective_window_tokens, &source)
            };
            value["settled"] = json!(outcome.status == RunStatus::Succeeded);
            append_observed_event(
                &dispatcher,
                &sid,
                "context.usage",
                Some(outcome.run_id.as_str()),
                value,
                None,
                auth::now_ms(),
            );
        }
        if let Some(harness_context::SquashOutcome::DegradeToHandoffOnly { warning }) = &outcome.squash_outcome {
            append_observed_event(
                &dispatcher,
                &sid,
                "provider.warning",
                None,
                json!({"code":"SQUASH_HANDOFF_ONLY","message":warning}),
                None,
                auth::now_ms(),
            );
        }
        let run_id_str = outcome.run_id.as_str().to_owned();
        if registry.decision.config().prefetch_next {
            append_observed_event(
                &dispatcher,
                &sid,
                "prefetch.turn_link",
                None,
                json!({"input_id":inp_id,"run_id":run_id_str}),
                None,
                auth::now_ms(),
            );
        }
        // Compare what this turn read with what prefetch gave it. Agent mode also records its cost.
        if let Some(prefetch_observations) = self.turn_observations(&sid).filter(|_| user.tracks_observations()) {
            waiting_for("prefetch_outcome");
            let (reads, tool_inputs) = prefetch_observations.take(&run_id_str);
            let status_str = serde_json::to_value(outcome.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let meta = crate::prefetch_outcome::PrefetchOutcomeMeta {
                prefetch_mode: user.prefetch_mode.clone(),
                subagent: user.agent.clone(),
            };
            write_prefetch_outcome_with_meta(
                &dispatcher,
                &sid,
                &inp_id,
                &run_id_str,
                &status_str,
                &user.slices,
                &reads,
                crate::prefetch_outcome::TurnSignals { final_text: &outcome.assistant_text, tool_inputs: &tool_inputs },
                Some(&meta),
            );
            let reg_ao = Arc::clone(&registry);
            let sid_ao = sid.clone();
            let inp_ao = inp_id.clone();
            let _ = tokio::task::spawn_blocking(move || reg_ao.check_prefetch_auto_off(&sid_ao, Some(&inp_ao))).await;
        }
        waiting_for("terminal_commit");
        let finalized = {
            let user = Arc::clone(&user);
            let (dispatcher, store, registry, sid, run_id) =
                (dispatcher.clone(), store.clone(), registry.clone(), sid.clone(), run_id_str.clone());
            tokio::task::spawn_blocking(move || {
                if let Err(error) = finalize_turn_outcome(
                    &dispatcher,
                    &store,
                    &registry,
                    &sid,
                    &run_id,
                    &user.features,
                    &mut outcome,
                    pending,
                    user.input_id.starts_with("jinp_"),
                    None,
                ) {
                    record_runtime_error(&dispatcher, &sid, Some(&run_id), "run.terminal", &error.to_string());
                    None
                } else {
                    Some(outcome)
                }
            })
            .await
        };
        if let Ok(Some(outcome)) = finalized {
            automation::TurnLifecycleHook::on_turn_finished(&registry.makefun, &store, &sid, &outcome);
            // A hot continuation is admitted only after the durable terminal event.
            // The actor can become idle before its server supervisor writes that event.
            if outcome.events.iter().any(|e| {
                matches!(e,
                PersistentEvent::RunFinished { reason, .. } if reason == "hot_deploy_continued")
            }) {
                if let Some(s) = self.sessions.lock().unwrap().get(&sid) {
                    s.session_tool_runner.jobs.wake_notifications();
                }
            }
            waiting_for("auto_handoff");
            let quota_write = quota.map(|q| q.persist(store.clone(), sid.clone(), run_id_str.clone()));
            let session_gate = self.session_gate(&sid);
            consider_auto_handoff(
                &registry,
                &store,
                &dispatcher,
                &session_gate,
                &self.rewinding,
                &sid,
                &run_id_str,
                &inp_id,
                &outcome,
            )
            .await;
            if guard.is_some() {
                // Keep the managed drain barrier until the optional asynchronous write is done.
                if let Some(write) = quota_write {
                    waiting_for("quota_write");
                    let _ = write.await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
