//! What the runtime needs from a model channel.

use super::*;

/// A boxed future that owns what it uses.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// What a model step sends, as it comes.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// A way to reach a model: an API, or a program behind a bridge.
pub trait RuntimeBackend: Send + Sync + 'static {
    fn capabilities(&self) -> RequestCapabilities;

    /// Resolve capabilities for the routed provider.
    fn capabilities_for(&self, _provider_id: &ProviderId) -> RequestCapabilities {
        self.capabilities()
    }

    /// A host may publish new local catalog entries after actor construction.
    /// This is a local lookup, not an invitation to probe the provider.
    fn discovered_models_for_explicit_lookup(&self) -> Option<Vec<harness_types::ModelPoolItem>> {
        None
    }

    /// Validate native anchors before commit; array backends need none.
    fn validate_rewind_target(
        &self,
        _session: &SessionId,
        _provider: &ProviderId,
        _anchor: &str,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Model-specific capacity; None preserves the existing policy.
    fn context_window_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// Effective prompt-cache lifetime for the routed model, including local
    /// model/provider overrides. None preserves the adapter capability default.
    fn cache_ttl_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// Model-declared max output; None keeps the request value.
    fn max_output_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// Backend-local conversation data size.
    fn session_data_bytes(&self, _session: &SessionId) -> u64 {
        0
    }

    /// Snapshot the public text already streamed for a run, including any unfinished step.
    fn streamed_assistant_text(&self, _run: &RunId) -> Option<String> {
        None
    }

    /// Remove only the abandoned attempt from the live preview before replaying an API step.
    fn discard_step_output(&self, _run: &RunId, _text: &str, _reasoning: &str) {}

    /// Results already executed inside a CLI turn; consuming these must never execute them again.
    fn take_completed_tools(&self, _session: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        Vec::new()
    }

    /// Persist routing changes before the next complete turn starts executing.
    fn on_turn_start(
        &self,
        _session: &SessionId,
        _run: &RunId,
        _events: &[PersistentEvent],
        _user_turn: bool,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Confirm a host-issued wrap against its still-live route and recovery receipt.
    fn quota_pause_confirmed(
        &self,
        _session: &SessionId,
        _run: &RunId,
        _target: &ResolvedModelTarget,
        _wrap: Option<&Value>,
    ) -> bool {
        false
    }

    /// Return true only after the host durably schedules recovery from a known quota reset.
    fn schedule_quota_recovery(&self, _session: &SessionId, _run: &RunId, _error: &ProviderError) -> bool {
        false
    }

    /// The way requests to this provider take. The host knows it; the name of a provider or of a model says nothing
    /// about it. `None`: the provider is gone, or it has no key.
    fn channel(&self, _session: &SessionId, _provider: &ProviderId) -> Option<ChannelKind> {
        Some(ChannelKind::Chat)
    }
    fn auto_thresholds(&self) -> (f64, f64, u8) {
        (0.6, 0.85, 3)
    }
    fn map_auto_effort(&self, _provider: &ProviderId, _model: &str, effort: ThinkingLevel) -> Option<ThinkingLevel> {
        Some(effort)
    }
    fn auto_selection_still_enabled(
        &self,
        _session: &SessionId,
        _mode: harness_types::auto_tier::AutoTierMode,
    ) -> bool {
        true
    }
    fn record_tier_decision(
        &self,
        _session: &SessionId,
        _run: &RunId,
        _message: Option<&MessageId>,
        _target: &ResolvedModelTarget,
        _decision: &harness_types::auto_tier::TierDecision,
    ) {
    }
    /// The next request of this session must open a new native window: the safety classifier refused the present one.
    fn arm_safety_window_switch(&self, _session: &SessionId) {}
    fn early_stop_enabled(&self) -> bool {
        false
    }
    fn early_stop_threshold(&self) -> f64 {
        harness_types::early_stop::DEFAULT_THRESHOLD
    }
    fn decide_early_stop(&self, _context: EarlyStopContext) -> BoxFuture<EarlyStopDecision> {
        Box::pin(async { EarlyStopDecision::unavailable("unconfigured") })
    }
    /// Host persists an event with run/step keys matching usage. Never changes routing.
    fn record_early_stop(
        &self,
        _context: &EarlyStopContext,
        _decision: &EarlyStopDecision,
        _resumed: bool,
        _reason: &str,
    ) {
    }

    fn at_cache_rebuild(&self, _provider: &ProviderId) -> BoxFuture<()> {
        Box::pin(async {})
    }

    fn cache_keepalive_policy(&self, _request: &PreparedRequest) -> Option<crate::cache_keepalive::Policy> {
        None
    }
    fn cache_keepalive_quota(&self, _request: &PreparedRequest) -> Option<f64> {
        None
    }
    /// Seconds until a pending subscription quota wake for this session (reset + resume delay).
    fn cache_keepalive_quota_wake(&self, _request: &PreparedRequest) -> Option<u64> {
        None
    }
    fn cache_keepalive(
        &self,
        _request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<crate::cache_keepalive::Probe, ProviderError>> {
        Box::pin(async { Err(ProviderError::Protocol { message: "cache keepalive unsupported".into() }) })
    }
    fn cache_keepalive_status(&self, _session: &SessionId, _status: Value) {}
    fn cache_keepalive_restore(
        &self,
        _session: &SessionId,
    ) -> Option<(PreparedRequest, crate::cache_keepalive::SavedKeeper)> {
        None
    }
    fn cache_keepalive_save(
        &self,
        _request: &PreparedRequest,
        _keeper: crate::cache_keepalive::SavedKeeper,
        _fresh: bool,
    ) {
    }
    fn cache_keepalive_invalidate(&self, _session: &SessionId) {}

    /// When a message that arrives during a turn reaches the model. A provider that is gone takes none.
    fn input_boundary(&self, session: &SessionId, provider: &ProviderId) -> InputBoundary {
        self.channel(session, provider).map_or(InputBoundary::NextTurn, ChannelKind::input_boundary)
    }

    fn run_step_with_dispatch(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
        dispatch: Option<Arc<crate::StepDispatch>>,
        _input_control: Arc<crate::TurnInputControl>,
        _stable_prefix: Option<StableDeveloperPrefix>,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        if let Some(dispatch) = dispatch {
            if let Err(error) = dispatch.begin() {
                return Box::pin(async { Err(error) });
            }
        }
        self.run_step(request, cancel)
    }

    /// Text-only consultation without touching the main live stream, tools or cache.
    fn run_shadow_consult(
        &self,
        _request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::CapabilityUnsupported { capability: "isolated shadow consultation".into() })
        })
    }

    /// Runs one model step.
    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>>;
}
