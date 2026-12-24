use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) fn invalidate_cache(&mut self, reason: &str) {
        // A control command may invalidate the baseline while a probe is in flight.
        // Drain that probe before starting a turn, but never persist its result.
        self.pending_cache_request = None;
        if let Some(probe) = &mut self.cache_probe {
            probe.invalidated = true;
        }
        self.backend.cache_keepalive_invalidate(&self.session_id);
        // 还没有任何真实请求时没有旧基线可作废；暂停会让首回合的冷写入也建不起基线。
        // With no request yet there is nothing stale; pausing would reject the first cold write as a baseline.
        if self.cache_request.is_some() {
            self.cache_keeper.pause(reason);
        }
    }

    /// Runs a change of the router. Model settings are sent to every open session, and most of them change nothing for
    /// this one. The cached prefix is lost only when the next request goes to another provider, model or thinking level
    /// than before.
    pub(super) fn retarget<R>(&mut self, change: impl FnOnce(&mut TierRouter) -> R) -> R {
        let before = self.tier_router.active().clone();
        let result = change(&mut self.tier_router);
        let now = self.tier_router.active();
        if now.provider_id != before.provider_id || now.model_id != before.model_id || now.thinking != before.thinking {
            self.invalidate_cache("configuration_changed");
            self.publish_cache_status(self.active_turn.is_some());
        }
        result
    }

    pub(super) fn commit_pending_cache_request(&mut self) {
        let Some((req, started, policy)) = self.pending_cache_request.take() else {
            return;
        };
        self.backend.cache_keepalive_invalidate(&self.session_id);
        if self.cache_request.as_ref().is_some_and(|(r, _)| {
            r.provider_id != req.provider_id || r.model_id != req.model_id || r.thinking != req.thinking
        }) {
            self.cache_keeper.pause("model_or_effort_changed");
        }
        self.cache_keeper.started = None;
        self.cache_keeper.count = 0;
        self.cache_keeper.failures = 0;
        self.cache_policy = policy;
        self.cache_request = Some((req, started));
    }

    pub(super) fn save_cache(&self, fresh: bool) {
        if let (Some((request, _)), Some(keeper)) =
            (&self.cache_request, self.cache_keeper.snapshot(self.clock.as_ref()))
        {
            self.backend.cache_keepalive_save(request, keeper, fresh);
        }
    }

    pub(super) fn update_cache_request_identity(&mut self, identity: &harness_types::NativeItem) {
        let Some((request, _)) = self.cache_request.as_mut() else {
            return;
        };
        let payload = &identity.payload;
        let provider = payload["provider_id"].as_str().filter(|provider| *provider != request.provider_id.as_str());
        let model = payload["model_id"].as_str().filter(|model| *model != request.model_id);
        let thinking = serde_json::from_value(payload["thinking"].clone()).ok().filter(|t| *t != request.thinking);
        if provider.is_some() || model.is_some() || thinking.is_some() {
            // The running step shares this request, so a change copies the prompt once.
            let request = Arc::make_mut(request);
            if let Some(provider) = provider {
                self.cache_keeper.pause("backend_changed");
                request.provider_id = ProviderId::new(provider);
            }
            if let Some(model) = model {
                request.model_id = model.into();
            }
            if let Some(thinking) = thinking {
                request.thinking = thinking;
            }
        }
        self.cache_policy = self.backend.cache_keepalive_policy(request);
    }

    pub(super) fn observe_cache_request(&mut self, observation: CacheRequestObservation) {
        self.commit_pending_cache_request();
        if self.cache_request.is_none() {
            return;
        }
        if let Some(identity) = observation.identity.as_ref() {
            self.update_cache_request_identity(identity);
        }
        let (started, write) = match self.cache_request.as_ref() {
            Some((request, step_started)) => {
                let at = if observation.from_step_usage { *step_started } else { observation.at };
                let write = if self.backend.tier_cache_provider_kind(&request.provider_id) == "agy" {
                    observation.write.max(observation.input_tokens)
                } else {
                    observation.write
                };
                (at, write)
            }
            None => return,
        };
        self.cache_keeper.baseline(started, observation.read, write);
        let at_ms = self.clock.now_ms().saturating_sub(
            i64::try_from(crate::clock_util::elapsed(self.clock.as_ref(), started).as_millis()).unwrap_or(0),
        );
        self.last_cache_activity_ms = Some(at_ms);
        self.publish_cache_status(true);
    }

    pub(super) fn publish_cache_status(&self, running: bool) {
        let Some(req) = self
            .cache_request
            .as_ref()
            .map(|(req, _)| req)
            .or_else(|| running.then(|| self.pending_cache_request.as_ref().map(|(req, _, _)| req)).flatten())
        else {
            return;
        };
        let Some(p) = self.backend.cache_keepalive_policy(req) else {
            return;
        };
        let reason = self.cache_keeper.reason_with(&p, running, self.backend.cache_keepalive_quota(req), |t| {
            crate::clock_util::elapsed(self.clock.as_ref(), t)
        });
        let elapsed = |t| crate::clock_util::elapsed(self.clock.as_ref(), t).as_millis() as i64;
        let now_ms = self.clock.now_ms();
        let ttl_ms = (p.ttl_secs as i64).saturating_mul(1000);
        let started_wall_ms = self.cache_keeper.started.map(|t| now_ms.saturating_sub(elapsed(t)));
        let last_activity_ms = started_wall_ms.or(self.last_cache_activity_ms);
        let raw_expires_at_ms = (ttl_ms > 0).then(|| started_wall_ms.map(|at| at.saturating_add(ttl_ms))).flatten();
        // While a turn is actively running, never expose an already-expired pre-turn timestamp
        // as `expires_at_ms` / `remaining_ms = 0`; report `null` until the active turn's first
        // real usage refreshes the baseline.
        let expires_at_ms = match raw_expires_at_ms {
            Some(exp) if running && exp <= now_ms => None,
            other => other,
        };
        let remaining_ms = expires_at_ms.map(|exp| (exp - now_ms).max(0));
        let cache_status = if running {
            "active_turn"
        } else {
            match remaining_ms {
                Some(ms) if ms > 0 => "warm",
                Some(_) => "expired",
                None => "unknown",
            }
        };
        let interval = p.effective_interval_secs();
        let next = self
            .cache_keeper
            .next_probe_in_ms(&p, |t| crate::clock_util::elapsed(self.clock.as_ref(), t))
            .map(|ms| now_ms.saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)));
        self.backend.cache_keepalive_status(
            &self.session_id,
            serde_json::json!({
                "expires_at_ms": expires_at_ms,
                "remaining_ms": remaining_ms,
                "last_activity_ms": last_activity_ms,
                "ttl_ms": ttl_ms,
                "ttl_secs": p.ttl_secs,
                "ttl_source": p.ttl_source,
                "interval_secs": interval,
                "interval_source": p.interval_source,
                "cache_metrics_note": p.cache_metrics_note,
                "count": self.cache_keeper.count,
                "failures": self.cache_keeper.failures,
                "max_idle_keepalives": p.max_idle,
                "max_idle_source": p.max_idle_source,
                "background_active": self.cache_keeper.background_active,
                "reason": reason,
                "quota_wake_in_secs": self.cache_keeper.quota_wake_in_secs,
                "next_at_ms": if reason.is_none() { next } else { None },
                "state": if reason.is_none() { "keeping_alive" } else { "stopped" },
                "turn_running": running,
                "cache_status": cache_status,
            }),
        );
    }
    /// The actor still receives user input, job notifications, control commands and
    /// in-flight probe completions directly. Only the idle keeper timer is coalesced.
    pub(super) fn idle_cache_deadline(&self, last_tick: tokio::time::Instant) -> Option<tokio::time::Instant> {
        self.cache_request.as_ref()?;
        let keeper = &self.cache_keeper;
        let start = keeper.started?;
        if keeper.paused.is_some() {
            return None;
        }
        let checked = last_tick.max(start);
        // No current policy can also mean a transient hot-deploy fence.
        let Some(p) = &self.cache_policy else {
            return Some(checked + Duration::from_secs(5));
        };
        let elapsed = |at| checked.saturating_duration_since(at);
        // Terminal keeper stop reasons (disabled / blocked / prefix_too_small / failure_limit /
        // idle_limit / ttl_expired / paused) cannot clear while idle; return None instead of
        // spinning every 1 second until TTL expiry.
        if let Some(reason) = keeper.reason_with(p, false, None, elapsed) {
            if reason != "quota_limit" {
                return None;
            }
        }
        let ttl = Duration::from_secs(p.ttl_secs).saturating_sub(elapsed(start));
        // Expiry was already observed; only fresh user/model work can establish
        // another baseline. Do not burn a database read per idle session/sec.
        if ttl.is_zero() {
            return None;
        }
        // Refresh dynamic quota/idle counters promptly while waiting or running a
        // background job, and at the existing 1s cadence once a probe is due.
        let cap = if keeper.background_active || keeper.quota_wake_in_secs.is_some() { 5_000 } else { 15_000 };
        let delay = keeper.next_probe_in_ms(p, elapsed).unwrap_or(cap).clamp(1_000, cap);
        // An idle session with nothing pending sleeps at the long cadence; only imminent work shortens it.
        Some(checked + ttl.min(Duration::from_millis(delay)))
    }

    pub(super) fn tick_cache_keepalive(&mut self) {
        self.cache_keeper.background(self.tools.has_background_work());
        let Some((req, _)) = &self.cache_request else {
            return;
        };
        let Some(p) = self.backend.cache_keepalive_policy(req) else {
            return;
        };
        if self.cache_policy.as_ref().is_some_and(|old| old.ttl_secs != p.ttl_secs || old.enabled != p.enabled) {
            self.invalidate_cache("ttl_configuration_changed");
        }
        self.cache_policy = Some(p.clone());
        let Some((req, _)) = &self.cache_request else {
            return;
        };
        self.cache_keeper.set_quota_wake(self.backend.cache_keepalive_quota_wake(req));
        if self.cache_keeper.due_with(&p, false, self.backend.cache_keepalive_quota(req), |t| {
            crate::clock_util::elapsed(self.clock.as_ref(), t)
        }) {
            let cancel = CancellationToken::new();
            self.cache_probe = Some(CacheProbe {
                started: crate::clock_util::now(self.clock.as_ref()),
                claude: self.backend.tier_cache_provider_kind(&req.provider_id).starts_with("claude"),
                invalidated: false,
                result: self.backend.cache_keepalive(PreparedRequest::clone(req), cancel.clone()),
                cancel,
            });
        } else {
            self.publish_cache_status(false);
        }
    }

    pub(super) fn complete_cache_probe(&mut self, result: Result<crate::cache_keepalive::Probe, ProviderError>) {
        let probe = self.cache_probe.take().expect("completed cache probe");
        if !probe.invalidated {
            let finished = crate::clock_util::now(self.clock.as_ref());
            let hit = self.cache_keeper.apply_probe(probe.started, finished, &result, probe.claude);
            self.save_cache(false);
            if hit {
                self.last_cache_activity_ms = Some(
                    self.clock.now_ms()
                        - crate::clock_util::elapsed(self.clock.as_ref(), probe.started).as_millis() as i64,
                );
            }
        }
        self.publish_cache_status(false);
    }
}
