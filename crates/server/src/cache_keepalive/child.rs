//! The caches of finished children: the server keeps them warm, because a child has no actor after its run.

use super::*;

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
        // 续用的子代理由新的真实请求接管，上一轮的保活任务不能再关掉它的会话。
        // A resumed child takes over; the previous keeper must not close its session later.
        if let Some(task) = self.cache_keepalive.child_tasks.lock().expect("child tasks").remove(id) {
            task.abort();
        }
        self.cache_keepalive.child_task_gens.lock().expect("child task gens").remove(id);
    }

    pub(crate) fn child_cache_start(&self, request: PreparedRequest) {
        let started = harness_runtime::clock_util::now(self.clock.as_ref());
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
            b.started = harness_runtime::clock_util::now(self.clock.as_ref());
            b.usage = None;
            // Do not use turn-wide usage (which still includes the old prefix).
            b.request_usage = true;
        }
    }

    pub(crate) fn child_cache_request_usage(&self, id: &str, read: u64, write: u64) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            b.started = harness_runtime::clock_util::now(self.clock.as_ref());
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
        let estimate_prefix = self.get_provider(b.request.provider_id.as_str()).is_some_and(|p| p.kind == "agy");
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

    fn publish_child_keeper(&self, request: &PreparedRequest, keeper: &mut Keeper, p: &Policy) -> bool {
        let clock = self.clock.as_ref();
        keeper.set_quota_wake(self.keeper_quota_wake(request));
        let elapsed = |t| harness_runtime::clock_util::elapsed(clock, t);
        let reason = keeper.reason_with(p, false, self.keeper_quota(request), elapsed);
        let interval = p.effective_interval_secs();
        let now_ms = clock.now_ms();
        let ttl_ms = (p.ttl_secs as i64).saturating_mul(1000);
        let age = keeper.started.map(|t| elapsed(t).as_millis() as i64);
        let last_activity_ms = age.map(|ms| now_ms.saturating_sub(ms));
        let expires_at_ms = last_activity_ms.map(|at| at.saturating_add(ttl_ms));
        let remaining_ms = expires_at_ms.map(|exp| exp.saturating_sub(now_ms).max(0));
        let cache_status = match remaining_ms {
            Some(ms) if ms > 0 => "warm",
            Some(_) => "expired",
            None => "unknown",
        };
        self.keeper_status(&request.session_id, json!({
            "state":if reason.is_none(){"keeping_alive"}else{"stopped"},"reason":reason,
            "turn_running":false,
            "cache_status":cache_status,
            "last_activity_ms":last_activity_ms,
            "ttl_ms":ttl_ms,
            "remaining_ms":remaining_ms,
            "expires_at_ms":expires_at_ms,
            "ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"interval_secs":interval,"interval_source":p.interval_source,
            "cache_metrics_note":p.cache_metrics_note,"count":keeper.count,"failures":keeper.failures,"max_idle_keepalives":p.max_idle,
            "max_idle_source":p.max_idle_source,"quota_wake_in_secs":keeper.quota_wake_in_secs,
            "next_at_ms":if reason.is_none(){keeper.next_probe_in_ms(p, elapsed)
                .map(|ms|now_ms.saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)))}else{None}
        }));
        reason.is_none()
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
        static CHILD_KEEPER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let gen = CHILD_KEEPER_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let quota_only = self.store().is_some_and(|store| {
            store.read_with(|db| harness_store::team::kind_for_card(db, request.session_id.as_str())).ok().flatten()
                == Some(harness_store::team::TeamKind::Resident)
        });
        let baseline_policy = self.child_keeper_policy(&request);
        self.publish_child_keeper(&request, &mut keeper, &baseline_policy);
        let weak = Arc::downgrade(self);
        let id = request.session_id.to_string();
        let task_id = id.clone();
        let (go, ready) = tokio::sync::oneshot::channel();
        let h = tokio::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            while let Some(registry) = weak.upgrade() {
                let Ok(permit) = registry.cache_keepalive.hot_probes.enter().await else {
                    let clock = registry.clock.clone();
                    drop(registry);
                    harness_runtime::clock_util::sleep_for(clock.as_ref(), Duration::from_secs(1)).await;
                    continue;
                };
                // Offload synchronous SQLite reads/writes from the 1s keeper loop off Tokio async workers.
                let tick_reg = Arc::clone(&registry);
                let tick_req = request.clone();
                let tick_base_ttl = baseline_policy.ttl_secs;
                let tick_base_enabled = baseline_policy.enabled;
                let Ok((returned_keeper, keep_running, due_probe)) = tokio::task::spawn_blocking(move || {
                    let mut keeper = keeper;
                    let p = tick_reg.child_keeper_policy(&tick_req);
                    if p.ttl_secs != tick_base_ttl || p.enabled != tick_base_enabled {
                        keeper.stop("ttl_configuration_changed");
                        if let Some(saved) = keeper.snapshot(tick_reg.clock.as_ref()) {
                            tick_reg.save_keeper(&tick_req, saved, false);
                        }
                    }
                    if quota_only && tick_reg.keeper_quota_wake(&tick_req).is_none() {
                        keeper.stop("quota_pause_ended");
                    }
                    if !tick_reg.publish_child_keeper(&tick_req, &mut keeper, &p) {
                        return (keeper, false, false);
                    }
                    let elapsed = |t| harness_runtime::clock_util::elapsed(tick_reg.clock.as_ref(), t);
                    let due = keeper.due_with(&p, false, tick_reg.keeper_quota(&tick_req), elapsed);
                    (keeper, true, due)
                })
                .await
                else {
                    break;
                };
                keeper = returned_keeper;
                if !keep_running {
                    break;
                }
                let clock = Arc::clone(&registry.clock);
                if due_probe {
                    let started = harness_runtime::clock_util::now(clock.as_ref());
                    let claude = registry
                        .get_provider(request.provider_id.as_str())
                        .is_some_and(|e| e.kind.starts_with("claude"));
                    let result = registry.keeper_probe(request.clone(), CancellationToken::new()).await;
                    let finished = harness_runtime::clock_util::now(clock.as_ref());
                    keeper.apply_probe(started, finished, &result, claude);
                    if let Some(saved) = keeper.snapshot(clock.as_ref()) {
                        let save_reg = Arc::clone(&registry);
                        let save_req = request.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            save_reg.save_keeper(&save_req, saved, false);
                        })
                        .await;
                    }
                }
                drop(permit);
                drop(registry);
                harness_runtime::clock_util::sleep_for(clock.as_ref(), Duration::from_secs(1)).await;
            }
            if let Some(r) = weak.upgrade() {
                // Only clean up if this generation is still the registered keeper for `id`
                // (never clobber a newer resumed run or replacement keeper).
                let is_current = {
                    let mut gens = r.cache_keepalive.child_task_gens.lock().expect("child task gens");
                    if gens.get(&id).copied() == Some(gen) {
                        gens.remove(&id);
                        r.cache_keepalive.child_tasks.lock().expect("tasks").remove(&id);
                        true
                    } else {
                        false
                    }
                };
                if is_current {
                    // A real resumed run owns its newly registered bridge; never close it here.
                    if !r.cache_keepalive.active_subagents.lock().expect("active subagents").contains(&id) {
                        r.agy_mcp().unregister_session(&id);
                        if let Some(b) = r.claude_bridge() {
                            b.close_session(&id);
                        }
                        if let Some(b) = r.agy_bridge() {
                            b.close_session(&id);
                        }
                    }
                    r.cache_keepalive.native.lock().expect("native").remove(&id);
                    r.cache_keepalive.parents.lock().expect("cache parents").remove(&id);
                    r.cache_keepalive.children.lock().expect("children").remove(&id);
                    r.cache_keepalive.child_parents.lock().expect("child parents").remove(&id);
                }
            }
        });
        {
            let mut gens = self.cache_keepalive.child_task_gens.lock().expect("child task gens");
            let mut tasks = self.cache_keepalive.child_tasks.lock().expect("child tasks");
            tasks.retain(|k, existing| {
                let keep = !existing.is_finished();
                if !keep {
                    gens.remove(k);
                }
                keep
            });
            gens.insert(task_id.clone(), gen);
            if let Some(prev) = tasks.insert(task_id, h) {
                prev.abort();
            }
        }
        let _ = go.send(());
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
