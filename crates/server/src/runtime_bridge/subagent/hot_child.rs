//! A child with an actor as a hot switch sees it: what moves, and how the next version takes it over.

use super::api::ChildMcpRegistration;
use super::execution::{ChildUsageMeter, Execution};
use super::settings::ChildSettings;
use super::supervise::{First, Reply};
use super::*;

/// What the actor of a child is built from, by the version that admits it and by one that takes it over.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ActorRecipe {
    pub provider_id: String,
    pub model_id: String,
    pub thinking: ThinkingLevel,
    #[serde(default)]
    pub persistent_account: Option<String>,
    pub tier: Tier,
    pub features: HarnessFeatures,
    pub settings: ChildSettings,
    pub window: u64,
    /// The prompt and the tools of the parent, which the first window of a fork continues.
    pub fork_prefix: Option<(Vec<String>, Value)>,
    /// Whether a fork over an API sends that list as it is. The versions before 1.0 did not.
    #[serde(default)]
    pub sends_whole_list: bool,
    pub tools: Value,
    pub team_job: Option<String>,
    pub team_lead: bool,
    pub team_resume: bool,
    pub parent_browser_enabled: bool,
    pub fork_catalog: Option<(String, Vec<Value>)>,
}

impl ActorRecipe {
    /// The versions before 1.0 sent the list of a fork without `deploy_hot` and with the tools of its window last. A fork
    /// that one of them began goes on like that: another list would cost it its cache.
    fn keep_the_list_it_sent(&mut self) {
        // The bridges have the list of a fork in `fork_catalog`, and always sent it as it is.
        if std::mem::replace(&mut self.sends_whole_list, true) || self.fork_catalog.is_some() {
            return;
        }
        let list = self.fork_prefix.as_mut().and_then(|(_, schema)| schema["tools"].as_array_mut());
        let Some(tools) = list else { return };
        tools.retain(|tool| tool["name"] != "deploy_hot");
        tools.sort_by_key(|tool| tool["name"].as_str().is_some_and(crate::bridge_mcp::window::tool));
    }
}

/// Everything the original dispatch future needs *after* admission. No second dispatch,
/// reconstructed brief, or synthesized parent result is involved in completing this job.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct HotChild {
    pub child_id: String,
    pub parent_id: String,
    pub(super) recipe: ActorRecipe,
    pub(super) terminal: Terminal,
    /// The job and the run that asked for it, for a child in the background.
    pub(super) job: Option<(String, String)>,
    pub(super) resident: bool,
    pub(super) timeout_ms: u64,
    pub(super) timeout_at: Option<i64>,
    pub(super) started_at: i64,
    pub(super) resume_fallback_reason: Option<String>,
    pub(super) partial: SubagentPartialState,
    pub(super) changes: usize,
    pub(super) notification: bool,
    pub(super) max_output: u64,
    pub(super) dispatch_seq: Option<u64>,
}

impl HotChild {
    pub(in crate::runtime_bridge) fn foreground_parent(&self) -> Option<&str> {
        self.job.is_none().then_some(self.parent_id.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeadlineGate {
    /// The watch may stop the child.
    Monitoring,
    /// A hot switch holds the child: nobody may stop it.
    Held,
    Stopping,
}

/// A child with an actor, shared by the watch over it and a hot switch.
pub(in crate::runtime_bridge) struct OwnedChild {
    phase: tokio::sync::watch::Sender<DeadlineGate>,
    pub(super) saved: Mutex<HotChild>,
    pub(super) handle: SessionActorHandle,
    pub(super) runner: Arc<SessionToolRunner>,
    pub(super) execution: Arc<Execution>,
    pub(super) detached: Arc<AtomicBool>,
}

impl OwnedChild {
    pub(super) fn new(
        saved: HotChild,
        handle: SessionActorHandle,
        runner: Arc<SessionToolRunner>,
        execution: Arc<Execution>,
    ) -> Self {
        let phase = tokio::sync::watch::channel(DeadlineGate::Monitoring).0;
        Self { phase, saved: Mutex::new(saved), handle, runner, execution, detached: Arc::default() }
    }

    /// Waits for the right to stop the child. A timeout can expire while the standby validates the
    /// manifest. The original deadline stays, but a parked SDK is not cancelled in the middle of its transfer.
    pub(super) async fn begin_stop(&self) {
        let mut gate = self.phase.subscribe();
        while !self.turn_gate(DeadlineGate::Monitoring, DeadlineGate::Stopping) {
            if gate.changed().await.is_err() {
                return;
            }
        }
    }

    /// False when the gate is not in the state from.
    fn turn_gate(&self, from: DeadlineGate, to: DeadlineGate) -> bool {
        self.phase.send_if_modified(|gate| {
            let turns = *gate == from;
            if turns {
                *gate = to;
            }
            turns
        })
    }
}

impl ProviderRegistry {
    pub(super) fn manages_child_handoffs(&self) -> bool {
        self.claude_bridge().is_some_and(|bridge| {
            bridge.supports_hot_attach() && bridge.channel() != harness_providers::ClaudeChannel::InteractiveCli
        }) && self.bridge_mcp().hot_managed_callbacks()
    }

    pub(super) fn hot_foreground_id(&self, parent: &str, call: &CallId) -> Option<String> {
        self.subagent_runs.lock().unwrap().iter().filter(|(_, r)| r.parent == parent).find_map(|(id, r)| {
            let hot = r.hot.as_ref()?;
            let s = hot.saved.lock().unwrap();
            (s.job.is_none() && &s.terminal.call_id == call).then(|| id.clone())
        })
    }

    pub(in crate::runtime_bridge) fn hot_child_actors(
        &self,
    ) -> Vec<(String, SessionActorHandle, Arc<SessionToolRunner>)> {
        self.subagent_runs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, run)| {
                let hot = run.hot.as_ref()?;
                Some((id.clone(), hot.handle.clone(), hot.runner.clone()))
            })
            .collect()
    }

    pub(in crate::runtime_bridge) fn hot_foreground_parent(&self, sid: &str) -> Option<String> {
        let live = self.subagent_runs.lock().unwrap();
        let saved = live.get(sid)?.hot.as_ref()?.saved.lock().unwrap();
        saved.foreground_parent().map(str::to_owned)
    }

    pub(in crate::runtime_bridge) fn hot_child_snapshot(&self, sid: &str) -> Option<HotChild> {
        let live = self.subagent_runs.lock().unwrap();
        let run = live.get(sid)?;
        let hot = run.hot.as_ref()?;
        if run.cancel.is_cancelled() {
            return None;
        }
        hot.turn_gate(DeadlineGate::Monitoring, DeadlineGate::Held);
        if *hot.phase.borrow() != DeadlineGate::Held {
            return None;
        }
        let mut saved = hot.saved.lock().unwrap().clone();
        saved.partial = hot.execution.partial.lock().unwrap().clone();
        saved.dispatch_seq = run.dispatch_seq;
        if !saved.terminal.automatic {
            let elapsed = hot.execution.activity.idle_elapsed();
            if let Some(elapsed) = elapsed {
                let remaining = saved.timeout_ms.saturating_sub(elapsed.as_millis() as u64);
                saved.timeout_at = Some(auth::now_ms().saturating_add(remaining as i64));
            }
        }
        Some(saved)
    }

    pub(in crate::runtime_bridge) fn hot_release_children(&self) {
        for live in self.subagent_runs.lock().unwrap().values() {
            if let Some(hot) = &live.hot {
                hot.turn_gate(DeadlineGate::Held, DeadlineGate::Monitoring);
            }
        }
    }

    pub(in crate::runtime_bridge) fn hot_detach_child(&self, sid: &str) -> std::result::Result<(), String> {
        let live = self.subagent_runs.lock().unwrap();
        let hot = live.get(sid).and_then(|r| r.hot.as_ref()).ok_or("missing child supervisor")?;
        hot.detached.store(true, Ordering::Release);
        Ok(())
    }
}

pub(in crate::runtime_bridge) struct PreparedChild {
    pub(in crate::runtime_bridge) handle: SessionActorHandle,
    pub(in crate::runtime_bridge) cancel: CancellationToken,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    state: Arc<OwnedChild>,
    parent: Arc<SessionToolRunner>,
    done: CancellationToken,
}

impl PreparedChild {
    pub(in crate::runtime_bridge) fn wrap_stream(
        &self,
        stream: ModelStream,
        registry: Arc<ProviderRegistry>,
    ) -> ModelStream {
        let sid = self.state.runner.session_id.clone();
        let execution = self.state.execution.clone();
        Box::pin(stream.inspect(move |ev| {
            if let Ok(event) = ev {
                execution.observe(&sid, &registry, event)
            }
        }))
    }
}

impl RuntimeService {
    pub(in crate::runtime_bridge) fn hot_prepare_child(
        &self,
        mut saved: HotChild,
    ) -> std::result::Result<PreparedChild, String> {
        saved.recipe.keep_the_list_it_sent();
        let registry = &self.registry;
        let parent = self.parent_of_moved_child(&saved.parent_id)?;
        let slots = parent.child_slots.clone();
        let slot = slots.map(|slots| slots.try_acquire_owned()).transpose();
        let slot = slot.map_err(|_| "restored child count exceeds session limit")?;
        let (recipe, terminal) = (&saved.recipe, &saved.terminal);
        let (id, parent_id) = (saved.child_id.clone(), saved.parent_id.clone());
        let permissions = if saved.job.is_some() {
            Arc::new(parent.permissions.for_background_child(&parent_id, &id))
        } else {
            parent.permissions.clone()
        };
        let meter = recipe.settings.calls_tools_itself().then(|| {
            let job = saved.job.as_ref().map(|(job, _)| job.clone());
            ChildUsageMeter::new(self.store.clone(), parent_id.clone(), job, terminal, saved.started_at)
        });
        let fork_catalog = recipe
            .fork_catalog
            .as_ref()
            .map(|(id, tools)| crate::bridge_mcp::PinnedBridgeCatalog { id: id.clone(), tools: tools.clone().into() });
        let execution = Arc::new(Execution::new(recipe, saved.resident, fork_catalog, meter, saved.partial.clone()));
        let context =
            reconstruct_session_context_from_events(&self.store, &SessionId::new(&id)).map_err(|e| e.to_string())?;
        let (handle, runner) = parent.spawn_child_actor(
            &id,
            recipe,
            registry.clone(),
            execution.clone(),
            permissions,
            1,
            Some(context),
        )?;
        if saved.job.is_none() {
            let mut replies = parent.hot_child_replies.lock().unwrap();
            replies.entry(terminal.call_id.to_string()).or_insert_with(|| tokio::sync::watch::channel(None).0);
        }
        let (dispatch_seq, readonly) = (saved.dispatch_seq, terminal.readonly);
        let (cancel, done) = (CancellationToken::new(), CancellationToken::new());
        let state = Arc::new(OwnedChild::new(saved, handle.clone(), runner, execution));
        registry.subagent_runs.lock().unwrap().insert(
            id.clone(),
            subagent_background::LiveRun {
                parent: parent_id.clone(),
                cancel: cancel.clone(),
                done: done.clone(),
                dispatch_seq,
                readonly,
                hot: Some(state.clone()),
                started_ms: auth::now_ms(),
            },
        );
        if dispatch_seq.is_some() {
            registry.cache_keepalive.active_subagents.lock().unwrap().insert(id.clone());
        }
        registry.cache_keepalive.child_parents.lock().unwrap().insert(id, parent_id.clone());
        *registry.cache_keepalive.subagents.lock().unwrap().entry(parent_id).or_default() += 1;
        Ok(PreparedChild { handle, cancel, state, parent, done, slot })
    }

    /// A lead can be a private child itself; its original runner is reconstituted before its members.
    fn parent_of_moved_child(&self, id: &str) -> std::result::Result<Arc<SessionToolRunner>, String> {
        let lead = {
            let runs = self.registry.subagent_runs.lock().unwrap();
            runs.get(id).and_then(|run| run.hot.as_ref()).map(|hot| hot.runner.clone())
        };
        if let Some(runner) = lead {
            return Ok(runner);
        }
        self.ensure_session(id).map_err(|e| e.to_string())?;
        let sessions = self.sessions.lock().unwrap();
        Ok(sessions.get(id).ok_or("missing parent runner")?.session_tool_runner.clone())
    }

    pub(in crate::runtime_bridge) fn hot_finish_child(
        &self,
        prepared: PreparedChild,
        pending: turns::PendingSubmission,
        reply: Reply,
    ) {
        let registry = self.registry.clone();
        let counts = self.pending_submissions.clone();
        let PreparedChild { state, parent, cancel, done, slot, .. } = prepared;
        let saved = state.saved.lock().unwrap().clone();
        let id = saved.child_id.clone();
        let _parent_pending =
            saved.job.is_none().then(|| turns::PendingSubmission::new(counts, saved.parent_id.clone()));
        let guard = ChildGuard::new(LiveChild {
            registry: registry.clone(),
            id: id.clone(),
            parent_id: saved.parent_id.clone(),
            done,
            cancel: cancel.clone(),
            approvals: saved.job.as_ref().map(|_| state.runner.permissions.clone()),
            keep_cache: saved.job.is_none(),
            resident: saved.resident,
        });
        tokio::spawn(async move {
            let _slot = slot;
            let _parent_pending = _parent_pending;
            let registration = ChildMcpRegistration::new(&registry, &id, &state);
            let report = parent.supervise_child(&registry, state, cancel, pending, First::Attach(reply)).await;
            drop(registration);
            if guard.handed_off() {
                return;
            }
            let key = saved.terminal.call_id.to_string();
            let job = saved.job.map(|(job, origin_run)| subagent_background::Job {
                id: job,
                origin_run,
                child: id,
                parent: saved.parent_id,
                call: key.clone(),
                team: None,
            });
            let duration = auth::now_ms().saturating_sub(saved.started_at).max(0) as u64;
            let (exec, _) = parent.finish_delegation(saved.terminal, report, Some(guard), job.as_ref(), duration).await;
            if job.is_none() {
                if let Some(tx) = parent.hot_child_replies.lock().unwrap().get(&key) {
                    tx.send_replace(Some(exec));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;
