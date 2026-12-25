//! The caches of finished children: the server keeps them warm, because a child has no actor after its run.

use super::*;
use harness_runtime::clock_util;
use std::sync::{atomic, Weak};

impl ProviderRegistry {
    pub(crate) fn stop_child_keepers(&self) {
        for (_, h) in self.cache_keepalive.child_tasks.lock().expect("child tasks").drain() {
            h.abort();
        }
        self.cache_keepalive.child_task_gens.lock().expect("child task gens").clear();
        self.cache_keepalive.children.lock().expect("children").clear();
    }

    pub(crate) fn clear_child_cache(&self, id: &str) {
        self.invalidate_keeper(id);
        let state = &self.cache_keepalive;
        if let Some(task) = state.child_tasks.lock().expect("child tasks").remove(id) {
            task.abort();
        }
        state.child_task_gens.lock().expect("child task gens").remove(id);
        state.children.lock().expect("children").remove(id);
        state.child_parents.lock().expect("child parents").remove(id);
        state.native.lock().expect("native").remove(id);
        state.parents.lock().expect("cache parents").remove(id);
        state.status.lock().expect("cache status").remove(id);
    }

    pub(crate) fn stop_child_keeper_for_request(&self, id: &str) {
        self.invalidate_keeper(id);
        // A resumed child takes over; the previous keeper must not close its session later.
        if let Some(task) = self.cache_keepalive.child_tasks.lock().expect("child tasks").remove(id) {
            task.abort();
        }
        self.cache_keepalive.child_task_gens.lock().expect("child task gens").remove(id);
    }

    pub(crate) fn child_cache_start(&self, request: PreparedRequest) {
        let started = clock_util::now(self.clock.as_ref());
        self.stop_child_keeper_for_request(request.session_id.as_str());
        self.child_cache_baseline(request, started);
    }

    pub(crate) fn child_cache_baseline(&self, request: PreparedRequest, started: tokio::time::Instant) {
        self.cache_keepalive.children.lock().expect("child baselines").insert(
            request.session_id.as_str().into(),
            ChildBaseline { request, started, usage: None, request_usage: false },
        );
    }

    pub(crate) fn child_cache_usage(&self, id: &str, usage: &TokenUsage) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            if !b.request_usage {
                b.usage = Some(usage.clone());
            }
        }
    }

    pub(crate) fn child_cache_new_window(&self, id: &str) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            b.started = clock_util::now(self.clock.as_ref());
            b.usage = None;
            // Do not use turn-wide usage (which still includes the old prefix).
            b.request_usage = true;
        }
    }

    pub(crate) fn child_cache_request_usage(&self, id: &str, read: u64, write: u64) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            b.started = clock_util::now(self.clock.as_ref());
            b.request_usage = true;
            b.usage = Some(TokenUsage { cache_read_tokens: read, cache_write_tokens: write, ..Default::default() });
        }
    }

    pub(crate) fn child_has_reusable_cache(&self, id: &str) -> bool {
        self.cache_keepalive
            .children
            .lock()
            .expect("child baselines")
            .get(id)
            .and_then(|baseline| baseline.usage.as_ref())
            .is_some_and(|usage| usage.cache_read_tokens > 0 || usage.cache_write_tokens > 0)
    }

    pub(crate) fn finish_child_cache(self: &Arc<Self>, id: &str) -> bool {
        let baseline = self.cache_keepalive.children.lock().expect("child baselines").remove(id);
        let Some(b) = baseline else {
            return false;
        };
        let Some(u) = b.usage else {
            return false;
        };
        let baseline_policy = self.keeper_policy(&b.request);
        let estimate_prefix = self.channel(b.request.provider_id.as_str(), None).is_some_and(ChannelKind::is_agy);
        if !baseline_policy.enabled {
            return false;
        }
        let mut keeper = Keeper::default();
        keeper.baseline(
            b.started,
            u.cache_read_tokens,
            u.cache_write_tokens.max(if estimate_prefix { u.input_tokens } else { 0 }),
        );
        if let Some(saved) = keeper.snapshot(self.clock.as_ref()) {
            self.save_keeper(&b.request, saved, true);
        }
        self.spawn_child_keeper(b.request, keeper);
        true
    }

    pub(crate) fn resume_child_keeper(self: &Arc<Self>, id: &str, parent: String) {
        let Some((request, saved)) = self.load_keeper(id) else {
            return;
        };
        let p = self.keeper_policy(&request);
        let keeper = Keeper::restore(saved, self.clock.as_ref(), p.ttl_secs);
        self.cache_keepalive.child_parents.lock().expect("child parents").insert(id.into(), parent);
        let kind = self
            .store()
            .and_then(|store| store.read_with(|db| harness_store::team::kind_for_card(db, id)).ok().flatten());
        let not_eligible = match kind {
            Some(harness_store::team::TeamKind::OneShot | harness_store::team::TeamKind::Review) => true,
            Some(harness_store::team::TeamKind::Resident) => self.keeper_quota_wake(&request).is_none(),
            _ => false,
        };
        if not_eligible {
            self.clear_child_cache(id);
            return;
        }
        self.spawn_child_keeper(request, keeper);
    }

    /// Shows the state of a keeper. False: it has stopped.
    fn publish_child_keeper(&self, request: &PreparedRequest, keeper: &mut Keeper, policy: &Policy) -> bool {
        keeper.set_quota_wake(self.keeper_quota_wake(request));
        let status = keeper.status(self.clock.as_ref(), policy, false, self.keeper_quota(request), None);
        let kept = status["reason"].is_null();
        self.keeper_status(&request.session_id, status);
        kept
    }

    fn child_keeper_policy(&self, request: &PreparedRequest) -> Policy {
        let mut p = self.keeper_policy(request);
        let settings = self.cache_keepalive.settings.lock().expect("cache settings");
        p.max_idle = settings
            .model_max_idle_keepalives
            .get(request.provider_id.as_str())
            .and_then(|m| m.get(&request.model_id))
            .copied()
            .or_else(|| settings.provider_max_idle_keepalives.get(request.provider_id.as_str()).copied())
            .unwrap_or(settings.subagent_max_idle_keepalives);
        p
    }

    fn spawn_child_keeper(self: &Arc<Self>, request: PreparedRequest, mut keeper: Keeper) {
        static GENERATION: atomic::AtomicU64 = atomic::AtomicU64::new(1);
        let generation = GENERATION.fetch_add(1, atomic::Ordering::Relaxed);
        let quota_only = self.store().is_some_and(|store| {
            store.read_with(|db| harness_store::team::kind_for_card(db, request.session_id.as_str())).ok().flatten()
                == Some(harness_store::team::TeamKind::Resident)
        });
        let baseline = self.child_keeper_policy(&request);
        self.publish_child_keeper(&request, &mut keeper, &baseline);
        let id = request.session_id.to_string();
        // The task waits until it is registered, so that it finds itself there when it ends.
        let (go, ready) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn({
            let (registry, id) = (Arc::downgrade(self), id.clone());
            async move {
                if ready.await.is_err() {
                    return;
                }
                keep_child_warm(registry.clone(), Arc::new(request), keeper, baseline, quota_only).await;
                if let Some(registry) = registry.upgrade() {
                    registry.forget_child_keeper(&id, generation);
                }
            }
        });
        {
            let mut generations = self.cache_keepalive.child_task_gens.lock().expect("child task gens");
            let mut tasks = self.cache_keepalive.child_tasks.lock().expect("child tasks");
            tasks.retain(|id, task| {
                let running = !task.is_finished();
                if !running {
                    generations.remove(id);
                }
                running
            });
            generations.insert(id.clone(), generation);
            if let Some(previous) = tasks.insert(id, task) {
                previous.abort();
            }
        }
        let _ = go.send(());
    }

    /// One look at the keeper of a child. Reads the database, and writes to it when the settings have changed.
    fn look_at_child_keeper(
        &self,
        request: &PreparedRequest,
        keeper: &mut Keeper,
        baseline: &Policy,
        quota_only: bool,
    ) -> ChildKeeperState {
        let policy = self.child_keeper_policy(request);
        if policy.ttl_secs != baseline.ttl_secs || policy.enabled != baseline.enabled {
            keeper.stop("ttl_configuration_changed");
            if let Some(saved) = keeper.snapshot(self.clock.as_ref()) {
                self.save_keeper(request, saved, false);
            }
        }
        if quota_only && self.keeper_quota_wake(request).is_none() {
            keeper.stop("quota_pause_ended");
        }
        if !self.publish_child_keeper(request, keeper, &policy) {
            return ChildKeeperState::Stopped;
        }
        let elapsed = |at| clock_util::elapsed(self.clock.as_ref(), at);
        if keeper.due_with(&policy, false, self.keeper_quota(request), elapsed) {
            ChildKeeperState::Due
        } else {
            ChildKeeperState::Waiting
        }
    }

    /// Sends the request that keeps the cache of a child, and saves what the keeper makes of the answer.
    async fn probe_child_cache(self: &Arc<Self>, request: &Arc<PreparedRequest>, keeper: &mut Keeper) {
        let clock = self.clock.as_ref();
        let started = clock_util::now(clock);
        let claude = self.channel(request.provider_id.as_str(), None).is_some_and(ChannelKind::is_claude);
        let result = self.keeper_probe(PreparedRequest::clone(request), CancellationToken::new()).await;
        keeper.apply_probe(started, clock_util::now(clock), &result, claude);
        if let Some(saved) = keeper.snapshot(clock) {
            let (registry, request) = (Arc::clone(self), Arc::clone(request));
            let _ = tokio::task::spawn_blocking(move || registry.save_keeper(&request, saved, false)).await;
        }
    }

    /// Drops what the server held for a finished child whose keeper has ended.
    fn forget_child_keeper(&self, id: &str, generation: u64) {
        let state = &self.cache_keepalive;
        {
            let mut generations = state.child_task_gens.lock().expect("child task gens");
            if generations.get(id).copied() != Some(generation) {
                // A newer keeper or a new run of the child has taken over.
                return;
            }
            generations.remove(id);
            state.child_tasks.lock().expect("tasks").remove(id);
        }
        // A new run owns the bridge that it has registered: it must not be closed here.
        if !state.active_subagents.lock().expect("active subagents").contains(id) {
            self.bridge_mcp().unregister_session(id);
            if let Some(bridge) = self.claude_bridge() {
                bridge.close_session(id);
            }
            if let Some(bridge) = self.agy_bridge() {
                bridge.close_session(id);
            }
        }
        state.native.lock().expect("native").remove(id);
        state.parents.lock().expect("cache parents").remove(id);
        state.children.lock().expect("children").remove(id);
        state.child_parents.lock().expect("child parents").remove(id);
    }

    /// The view of a finished child shows why its keeper stopped. That answer goes when there are too many of them.
    pub(crate) fn keeper_status(&self, session: &SessionId, status: Value) {
        const KEPT: usize = 1_000;
        let mut states = self.cache_keepalive.status.lock().expect("cache status");
        if states.len() >= KEPT {
            states.retain(|_, state| state["state"] != "stopped");
        }
        states.insert(session.as_str().into(), status);
    }
}

/// What a look at the keeper of a child found.
enum ChildKeeperState {
    Stopped,
    Waiting,
    Due,
}

/// Looks at the keeper of a child once a second, until it stops or the server ends.
async fn keep_child_warm(
    registry: Weak<ProviderRegistry>,
    request: Arc<PreparedRequest>,
    mut keeper: Keeper,
    baseline: Policy,
    quota_only: bool,
) {
    let baseline = Arc::new(baseline);
    while let Some(registry) = registry.upgrade() {
        let clock = Arc::clone(&registry.clock);
        // Counted from here. After the look, a step that the clock has made meanwhile would be slept through.
        let next_look = clock_util::now(clock.as_ref()) + Duration::from_secs(1);
        // The gate is closed during a hot deploy, which can still be taken back.
        if let Ok(_permit) = registry.cache_keepalive.hot_probes.enter().await {
            let look = {
                let (registry, request, baseline) =
                    (Arc::clone(&registry), Arc::clone(&request), Arc::clone(&baseline));
                move || {
                    let state = registry.look_at_child_keeper(&request, &mut keeper, &baseline, quota_only);
                    (keeper, state)
                }
            };
            let Ok((looked_at, state)) = tokio::task::spawn_blocking(look).await else {
                return;
            };
            keeper = looked_at;
            match state {
                ChildKeeperState::Stopped => return,
                ChildKeeperState::Waiting => {}
                ChildKeeperState::Due => registry.probe_child_cache(&request, &mut keeper).await,
            }
        }
        drop(registry);
        clock_util::sleep_until(clock.as_ref(), next_look).await;
    }
}
