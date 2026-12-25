//! One request that keeps a cache warm.

use super::{durable::load_durable, wire::limit_output, *};

/// Observation, not the scheduler's legacy positive-read flag. A valid probe
/// can read some cache and still pay to write most of its input. Without
/// telemetry (or on failure), we cannot infer a miss from zero defaults.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum CacheProbeOutcome {
    Unknown,
    // A read was reported; without write telemetry this does not assert zero writes.
    WarmRead,
    // Both counters are positive; this alone does not locate the rewritten tokens.
    PartialRead,
    ColdWrite,
}

impl CacheProbeOutcome {
    fn observe(succeeded: bool, usage: Option<&TokenUsage>) -> Self {
        let Some(usage) = usage.filter(|_| succeeded) else {
            return Self::Unknown;
        };
        let has_read = usage.cache_read_tokens > 0;
        let has_write = usage.cache_write_known && usage.cache_write_tokens > 0;
        match (has_read, has_write) {
            (true, true) => Self::PartialRead,
            (true, false) => Self::WarmRead,
            (false, true) => Self::ColdWrite,
            (false, false) => Self::Unknown,
        }
    }
}

impl ProviderRegistry {
    pub(crate) fn keeper_probe(
        &self,
        req: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<Probe, ProviderError>> {
        let p = self.keeper_policy(&req);
        let registered = self.provider_registration(req.provider_id.as_str());
        let kind = registered.as_ref().map(|(entry, _)| entry.kind.clone()).unwrap_or_default();
        let native = self.cache_keepalive.native.lock().expect("cache native").get(req.session_id.as_str()).cloned();
        let parent =
            self.cache_keepalive.child_parents.lock().expect("child parents").get(req.session_id.as_str()).cloned();
        let claude = self.claude_bridge();
        let store_for_durable = kind.starts_with("claude").then(|| self.store()).flatten();
        let clock = self.clock.clone();
        let wall_now = clock.now_ms();
        // The retained SDK baseline must match the current bridge channel.
        // An OAuth request may have pinned an account different from the globally active one;
        // on that route trust only the error from this probe itself.
        let known_reset = kind
            .starts_with("claude")
            .then(|| {
                self.keeper_reported_reset_at_ms(
                    req.session_id.as_str(),
                    parent.as_deref(),
                    req.provider_id.as_str(),
                    &req.model_id,
                    wall_now,
                )
            })
            .flatten();

        let dispatcher = self.dispatcher.clone();
        Box::pin(async move {
            let durable = match store_for_durable {
                Some(store) => {
                    let sid = req.session_id.as_str().to_owned();
                    tokio::task::spawn_blocking(move || load_durable(&store, &sid)).await.ok().flatten()
                }
                None => None,
            };
            let started = crate::auth::now_ms();
            let key = format!("{}:keepalive:{started}", req.step_id.as_str());
            let mut usage = None;
            let mut cost = None;
            let mut output_limit = None;
            let work = async {
                let (entry, registration) = registered.ok_or_else(registration_changed)?;
                if registration.is_revoked() {
                    return Err(registration_changed());
                }
                if !p.enabled || p.blocked_reason.is_some() {
                    return Err(ProviderError::Protocol {
                        message: p.blocked_reason.clone().unwrap_or_else(|| "disabled".into()),
                    });
                }
                if kind == "agy" {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "AGY 不支持已验证的无历史续期，已停用保活".into(),
                    });
                }
                if kind.starts_with("claude") {
                    output_limit = Some(4);
                    let claude = claude
                        .ok_or_else(|| ProviderError::Protocol { message: "Claude bridge unavailable".into() })?;
                    let (u, c, cap) = if let Some((record, session)) = durable {
                        let mismatch =
                            || ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() };
                        let session = session.ok_or_else(mismatch)?;
                        let age = wall_now.saturating_sub(record.keeper.started_ms);
                        if !session.idle
                            || session.guard != record.guard
                            || session.native_id.as_deref() != Some(record.native.native_id.as_str())
                            || record.backend != kind
                            || record.provider != req.provider_id.as_str()
                            || record.model != req.model_id
                            || p.ttl_secs != record.ttl_secs
                            || age < 0
                            || age as u64 >= p.ttl_secs.saturating_mul(1000)
                        {
                            return Err(mismatch());
                        }
                        let cwd = tokio::fs::canonicalize(&session.cwd).await.unwrap_or(session.cwd);
                        let remaining =
                            Duration::from_millis(p.ttl_secs.saturating_mul(1000).saturating_sub(age as u64));
                        claude
                            .restored_cache_keepalive(
                                req.session_id.as_str(),
                                cwd,
                                record.native,
                                remaining,
                                cancel.clone(),
                            )
                            .await?
                    } else if req.step_id.as_str().ends_with(":restored-claude") {
                        return Err(ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() });
                    } else {
                        claude.cache_keepalive(req.session_id.as_str()).await?
                    };
                    usage = Some(u);
                    cost = c;
                    output_limit = cap;
                } else {
                    let NativeBaseline { registration: captured, mut wire } =
                        native.ok_or_else(registration_changed)?;
                    if !Arc::ptr_eq(&registration, &captured) {
                        return Err(registration_changed());
                    }
                    let provider = entry.provider.ok_or_else(registration_changed)?;
                    if wire.provider_id != req.provider_id || wire.model_id != req.model_id {
                        return Err(ProviderError::Protocol {
                            message: "Backend changed: awaiting real request".into(),
                        });
                    }
                    if kind == "chatgpt" {
                        wire.payload["max_output_tokens"] = json!(1);
                        wire.payload["store"] = json!(false);
                    } else {
                        limit_output(&mut wire.payload);
                    }
                    output_limit = wire
                        .payload
                        .get("max_output_tokens")
                        .or_else(|| wire.payload.get("max_tokens"))
                        .or_else(|| wire.payload.get("max_completion_tokens"))
                        .and_then(Value::as_u64);
                    // Keep model/system/tools/thinking/messages/cache breakpoints byte-for-byte.
                    let probe_cancel = registration.revoked.child_token();
                    let _cancel_on_drop = probe_cancel.clone().drop_guard();
                    tokio::select! {
                        biased;
                        _ = registration.revoked.cancelled() => return Err(registration_changed()),
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        result = async {
                            let mut stream = registration.start(provider.as_ref(), wire, probe_cancel)?.await?;
                            while let Some(event) = stream.next().await {
                                if let ModelEvent::Usage { usage: u } = event? {
                                    usage = Some(u);
                                }
                            }
                            Ok::<(), ProviderError>(())
                        } => result?,
                    }
                }
                Ok::<(), ProviderError>(())
            };
            let result = match tokio::time::timeout(Duration::from_secs(75), work).await {
                Ok(r) => r,
                Err(_) => {
                    cancel.cancel();
                    Err(ProviderError::Protocol { message: "keepalive deadline exceeded".into() })
                }
            };
            // Keep the public legacy flag and scheduler behavior unchanged.
            let hit = Some(usage.as_ref().is_some_and(|u| u.cache_read_tokens > 0));
            let cache_outcome = CacheProbeOutcome::observe(result.is_ok(), usage.as_ref());
            let payload = json!({"request_key":key,"provider":req.provider_id,"model":req.model_id,"thinking":req.thinking,"usage":usage,"cost_usd":cost,"cost_basis":if cost.is_some(){"provider_reported"}else{"unknown"},"ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"cache_metrics_note":p.cache_metrics_note,"child_session_id":if parent.is_some(){Some(req.session_id.as_str())}else{None},"hit":hit,"cache_outcome":cache_outcome,"max_output_tokens":output_limit,"duration_ms":crate::auth::now_ms()-started,"status":if result.is_ok(){"succeeded"}else{"failed"},"error":result.as_ref().err().map(ToString::to_string)});
            let target_stream = parent.unwrap_or_else(|| req.session_id.as_str().to_owned());
            let observed_at = crate::auth::now_ms();
            let _ = tokio::task::spawn_blocking(move || {
                crate::runtime_bridge::observe_event(
                    &dispatcher,
                    &target_stream,
                    "cache.keepalive",
                    None,
                    payload,
                    None,
                    observed_at,
                );
            })
            .await;
            result
                .map(|_| Probe { usage, cost_usd: cost, hit })
                .map_err(|error| keeper_retry_hint(error, known_reset, clock.now_ms()))
        })
    }
}

/// Feed the already known deadline to the keeper only. Logged provider errors and quota wakes
/// keep their original meanings; an unknown/transport error never becomes a rate limit here.
fn keeper_retry_hint(mut error: ProviderError, known_reset: Option<i64>, now: i64) -> ProviderError {
    if let ProviderError::RateLimited { message, retry_after_ms } = &mut error {
        *retry_after_ms = (*retry_after_ms)
            .into_iter()
            .chain(
                harness_providers::quota_reset_from_message(message, now)
                    .into_iter()
                    .chain(known_reset)
                    .filter(|at| *at > now)
                    .map(|at| at.saturating_sub(now) as u64),
            )
            .max();
    }
    error
}
