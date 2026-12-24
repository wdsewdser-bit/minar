//! What the runtime needs from a model channel.

use super::*;

/// 零生命周期异步 Future 别名（SPEC 3.2）/ Lifetime-free boxed future alias (SPEC 3.2).
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 无状态模型事件流（SPEC 3.2）/ Streaming model event stream (SPEC 3.2).
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// 运行时后端抽象（无 `'a` 生命周期）/ Runtime model backend trait (lifetime-free).
pub trait RuntimeBackend: Send + Sync + 'static {
    /// 声明后端能力 / Return capability flags for this backend.
    fn capabilities(&self) -> RequestCapabilities;

    /// 路由后按目标供应商查询能力 / Resolve capabilities for the routed provider.
    fn capabilities_for(&self, _provider_id: &ProviderId) -> RequestCapabilities {
        self.capabilities()
    }

    /// A host may publish new local catalog entries after actor construction.
    /// This is a local lookup, not an invitation to probe the provider.
    fn discovered_models_for_explicit_lookup(&self) -> Option<Vec<harness_types::ModelPoolItem>> {
        None
    }

    /// 提交前验证原生锚点；纯数组后端无需外部预检 / Validate native anchors before commit; array backends need none.
    fn validate_rewind_target(
        &self,
        _session: &SessionId,
        _provider: &ProviderId,
        _anchor: &str,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// 模型特定容量，None 保留原策略 / Model-specific capacity; None preserves the existing policy.
    fn context_window_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// 模型声明的最大输出，None 沿用请求值 / Model-declared max output; None keeps the request value.
    fn max_output_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// 后端本地会话文件量 / Backend-local conversation data size.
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

    /// Disabled by default; semantic classification belongs to the shared host decision backend.
    /// Host supplies trusted backend kind; provider names and model IDs cannot imply subscription.
    fn tier_cache_provider_kind(&self, _provider: &ProviderId) -> String {
        "unknown".into()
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
    /// Arm a one-shot switch to a fresh native window for the next request of this session (safety block).
    /// Returns false when the host cannot switch windows for this route.
    fn arm_safety_window_switch(&self, _session: &SessionId) -> bool {
        false
    }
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

    /// Whether the actor or the native backend owns the tool loop for this route.
    fn input_boundary(&self, _session: &SessionId, _provider: &ProviderId, _run: &RunId) -> InputBoundary {
        InputBoundary::Api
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

    /// 启动单步模型请求流 / Start a single model inference step stream.
    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>>;
}
