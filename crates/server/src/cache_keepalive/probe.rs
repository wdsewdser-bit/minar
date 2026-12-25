//! One request that keeps a cache warm.

use super::{durable::load_durable, wire::limit_output, *};
use crate::runtime_bridge::ProviderEntry;
use harness_providers::ClaudeBridge;

/// A probe that takes longer has failed.
const DEADLINE: Duration = Duration::from_secs(75);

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

/// What a probe measured. One that fails halfway keeps what it has.
#[derive(Default)]
struct Measured {
    usage: Option<TokenUsage>,
    cost_usd: Option<f64>,
    max_output_tokens: Option<u64>,
}

/// One probe with everything it needs from the registry, which it must not keep alive while it waits.
struct CacheProbe {
    request: PreparedRequest,
    policy: Policy,
    registered: Option<(ChannelKind, ProviderEntry, Arc<ProviderRegistration>)>,
    native: Option<NativeBaseline>,
    claude: Option<Arc<ClaudeBridge>>,
    /// Has the record of a Claude conversation that an earlier process began.
    store: Option<Store>,
    called_at_ms: i64,
    cancel: CancellationToken,
}

impl CacheProbe {
    async fn run(mut self, measured: &mut Measured) -> std::result::Result<(), ProviderError> {
        let (channel, entry, registration) = self.registered.take().ok_or_else(prefix_changed)?;
        if registration.is_revoked() {
            return Err(prefix_changed());
        }
        if !self.policy.enabled || self.policy.blocked_reason.is_some() {
            let message = self.policy.blocked_reason.unwrap_or_else(|| "disabled".into());
            return Err(ProviderError::Protocol { message });
        }
        if !channel.is_claude() {
            return self.renew_native(channel, entry, registration, measured).await;
        }
        measured.max_output_tokens = Some(4);
        let (usage, cost_usd, max_output_tokens) = self.renew_claude(&entry.kind).await?;
        *measured = Measured { usage: Some(usage), cost_usd, max_output_tokens };
        Ok(())
    }

    /// Asks a copy of the Claude conversation: the one this process has open, or the one the database knows.
    async fn renew_claude(
        self,
        kind: &str,
    ) -> std::result::Result<(TokenUsage, Option<f64>, Option<u64>), ProviderError> {
        let claude =
            self.claude.ok_or_else(|| ProviderError::Protocol { message: "Claude bridge unavailable".into() })?;
        let sid = self.request.session_id.as_str();
        let saved = match self.store {
            Some(store) => {
                let sid = sid.to_owned();
                tokio::task::spawn_blocking(move || load_durable(&store, &sid)).await.ok().flatten()
            }
            None => None,
        };
        let Some((record, session)) = saved else {
            if self.request.step_id.as_str().ends_with(":restored-claude") {
                return Err(prefix_changed());
            }
            return claude.cache_keepalive(sid).await;
        };
        let session = session.ok_or_else(prefix_changed)?;
        let left = record
            .lifetime_left(&session, kind, &self.request, self.policy.ttl_secs, self.called_at_ms)
            .ok_or_else(prefix_changed)?;
        let cwd = tokio::fs::canonicalize(&session.cwd).await.unwrap_or(session.cwd);
        claude.restored_cache_keepalive(sid, cwd, record.native, left, self.cancel).await
    }

    /// Sends the last real request of the session again, for as short an answer as the provider allows.
    async fn renew_native(
        self,
        channel: ChannelKind,
        entry: ProviderEntry,
        registration: Arc<ProviderRegistration>,
        measured: &mut Measured,
    ) -> std::result::Result<(), ProviderError> {
        let NativeBaseline { registration: captured, mut wire } = self.native.ok_or_else(prefix_changed)?;
        if !Arc::ptr_eq(&registration, &captured) {
            return Err(prefix_changed());
        }
        let provider = entry.provider.ok_or_else(prefix_changed)?;
        if wire.provider_id != self.request.provider_id || wire.model_id != self.request.model_id {
            return Err(ProviderError::Protocol { message: "Backend changed: awaiting real request".into() });
        }
        // Model, system, tools, thinking, messages and cache breakpoints stay byte for byte.
        if channel == ChannelKind::ChatGpt {
            wire.payload["max_output_tokens"] = json!(1);
            wire.payload["store"] = json!(false);
        } else {
            limit_output(&mut wire.payload);
        }
        measured.max_output_tokens = ["max_output_tokens", "max_tokens", "max_completion_tokens"]
            .iter()
            .find_map(|limit| wire.payload.get(limit))
            .and_then(Value::as_u64);
        let stop = registration.revoked.child_token();
        let _stop_on_drop = stop.clone().drop_guard();
        tokio::select! {
            biased;
            _ = registration.revoked.cancelled() => Err(prefix_changed()),
            _ = self.cancel.cancelled() => Err(ProviderError::Cancelled),
            result = async {
                let mut stream = registration.start(provider.as_ref(), wire, stop)?.await?;
                while let Some(event) = stream.next().await {
                    if let ModelEvent::Usage { usage } = event? {
                        measured.usage = Some(usage);
                    }
                }
                Ok(())
            } => result,
        }
    }
}

impl ProviderRegistry {
    pub(crate) fn keeper_probe(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<Probe, ProviderError>> {
        let sid = request.session_id.as_str().to_owned();
        let policy = self.keeper_policy(&request);
        let registered = self
            .provider_registration(request.provider_id.as_str())
            .map(|(entry, registration)| (self.channel_of(&entry.kind, None), entry, registration));
        let claude = registered.as_ref().is_some_and(|(channel, ..)| channel.is_claude());
        let parent = self.cache_keepalive.child_parents.lock().expect("child parents").get(&sid).cloned();
        let clock = self.clock.clone();
        let called_at_ms = clock.now_ms();
        // An OAuth request may have pinned an account different from the globally active one;
        // on that route trust only the error from this probe itself.
        let known_reset = claude
            .then(|| {
                let provider = request.provider_id.as_str();
                self.keeper_reported_reset_at_ms(&sid, parent.as_deref(), provider, &request.model_id, called_at_ms)
            })
            .flatten();
        let started_ms = crate::auth::now_ms();
        let mut event = json!({
            "request_key": format!("{}:keepalive:{started_ms}", request.step_id.as_str()),
            "provider": request.provider_id,
            "model": request.model_id,
            "thinking": request.thinking,
            "ttl_secs": policy.ttl_secs,
            "ttl_source": policy.ttl_source,
            "cache_metrics_note": policy.cache_metrics_note,
            "child_session_id": parent.is_some().then_some(&sid),
        });
        let probe = CacheProbe {
            native: self.cache_keepalive.native.lock().expect("cache native").get(&sid).cloned(),
            claude: self.claude_bridge(),
            store: self.store(),
            cancel: cancel.clone(),
            request,
            policy,
            registered,
            called_at_ms,
        };
        let dispatcher = self.dispatcher.clone();
        Box::pin(async move {
            let mut measured = Measured::default();
            let result = tokio::time::timeout(DEADLINE, probe.run(&mut measured)).await.unwrap_or_else(|_| {
                cancel.cancel();
                Err(ProviderError::Protocol { message: "keepalive deadline exceeded".into() })
            });
            let Measured { usage, cost_usd, max_output_tokens } = measured;
            let hit = usage.as_ref().is_some_and(|usage| usage.cache_read_tokens > 0);
            let now_ms = crate::auth::now_ms();
            for (field, value) in [
                ("status", json!(if result.is_ok() { "succeeded" } else { "failed" })),
                ("error", json!(result.as_ref().err().map(ToString::to_string))),
                ("hit", json!(hit)),
                ("cache_outcome", json!(CacheProbeOutcome::observe(result.is_ok(), usage.as_ref()))),
                ("usage", json!(usage)),
                ("cost_usd", json!(cost_usd)),
                ("cost_basis", json!(if cost_usd.is_some() { "provider_reported" } else { "unknown" })),
                ("max_output_tokens", json!(max_output_tokens)),
                ("duration_ms", json!(now_ms - started_ms)),
            ] {
                event[field] = value;
            }
            let _ = tokio::task::spawn_blocking(move || {
                let stream = parent.as_deref().unwrap_or(&sid);
                crate::runtime_bridge::observe_event(&dispatcher, stream, "cache.keepalive", None, event, None, now_ms);
            })
            .await;
            result
                .map(|()| Probe { usage, cost_usd, hit: Some(hit) })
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
