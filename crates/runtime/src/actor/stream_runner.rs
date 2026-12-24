//! Runs what a turn waits for: a model request, a consultation or a batch of tools.

use super::*;

pub(super) async fn recv_cache_observation(
    observations: &mut Option<mpsc::Receiver<CacheRequestObservation>>,
) -> Option<CacheRequestObservation> {
    match observations {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) async fn poll_inflight(phase: &mut InFlightPhase) -> InFlightDone {
    match phase {
        InFlightPhase::BeforeNextStep(cancel) => {
            cancel.cancelled().await;
            InFlightDone::ParkedCancelled
        }
        InFlightPhase::ShadowConsult(target, handle) => InFlightDone::ShadowConsult(
            target.clone(),
            handle.await.unwrap_or_else(|error| {
                Err(ProviderError::Transport { message: format!("consult task failed: {error}"), retryable: false })
            }),
        ),
        InFlightPhase::DiagnosingToolLoop(handle) => {
            InFlightDone::ToolLoopDiagnosis(handle.await.unwrap_or_else(|error| {
                Err(ProviderError::Transport { message: format!("diagnosis task failed: {error}"), retryable: false })
            }))
        }
        InFlightPhase::DecidingEarlyStop(handle) => match handle.await {
            Ok((context, decision)) => InFlightDone::EarlyStop(context, decision),
            Err(_) => InFlightDone::EarlyStopPanicked,
        },
        InFlightPhase::RunningStep(handle) => match handle.await {
            Ok(res) => InFlightDone::Step(res),
            Err(join_err) => InFlightDone::Step(Err(ProviderError::Transport {
                message: format!("step task panicked: {join_err}"),
                retryable: false,
            }
            .into())),
        },
        InFlightPhase::RunningTools(handle) => match handle.await {
            Ok(items) => InFlightDone::Tools(items),
            Err(join_err) => InFlightDone::ToolsPanicked(format!("tool task panicked: {join_err}")),
        },
    }
}

pub(super) async fn execute_shadow_consult<B: RuntimeBackend>(
    backend: Arc<B>,
    request: PreparedRequest,
    cancel: CancellationToken,
    store: Option<Arc<Store>>,
    clock: Arc<dyn Clock>,
) -> Result<String, ProviderError> {
    let _cancel_on_exit = cancel.clone().drop_guard();
    let response = async {
        let stream = backend.run_shadow_consult(request.clone(), cancel.clone()).await?;
        let meter = hot::StepMeter {
            meter: harness_store::metering::RequestMeter::shadow_consult(store, &request),
            native_fence: None,
        };
        // Reuse stream metering without passing cache observations or native items to the actor.
        let (cache_observations, _) = mpsc::channel(1);
        let links = StepLinks {
            cancel: cancel.clone(),
            store: None,
            gate_context: None,
            context_sample: Default::default(),
            clock,
            cache_observations,
            fence: FenceSlot::default(),
        };
        let output = collect_step(stream, meter, links, StepModelOutput::default(), false)
            .await
            .map_err(|failure| failure.error)?;
        let text = consult_prefix(output.text.trim(), 8192);
        if text.is_empty() || !output.tool_calls.is_empty() {
            return Err(ProviderError::Protocol { message: "consultation did not return text-only advice".into() });
        }
        Ok(text.to_owned())
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ProviderError::Cancelled),
        result = tokio::time::timeout(Duration::from_secs(60), response) => result.unwrap_or_else(|_| {
            Err(ProviderError::Transport { message: "shadow consultation timed out".into(), retryable: true })
        }),
    }
}

/// How a step is sent, besides the request itself.
pub(super) struct StepDelivery {
    pub(super) epoch: u64,
    /// Queued inputs that go out with this request.
    pub(super) dispatch: Option<Arc<crate::StepDispatch>>,
    pub(super) input_control: Arc<crate::TurnInputControl>,
    /// The host may switch only after the usage of this native request is on disk.
    pub(super) measure_native_finalization: bool,
    /// The provider will write its cache again in full, so the backend may hold the request back for a moment.
    pub(super) cache_rebuild: bool,
    pub(super) stable_prefix: Option<StableDeveloperPrefix>,
}

pub(super) async fn execute_backend_step<B: RuntimeBackend>(
    backend: Arc<B>,
    req: Arc<PreparedRequest>,
    links: StepLinks,
    mut delivery: StepDelivery,
) -> Result<StepModelOutput, StepFailure> {
    let cancel = &links.cancel;
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled.into());
    }
    if delivery.cache_rebuild && req.thinking != ThinkingLevel::Persistent {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
            _ = backend.at_cache_rebuild(&req.provider_id) => {},
        }
    }

    // The HTTP adapter retries opening the stream. Only retry *after* output here,
    // before the actor can admit any of this attempt's tools. Never replay a CLI turn.
    let mut delays = [250, 750].into_iter().enumerate();
    let mut attempt = PreparedRequest::clone(&req);
    loop {
        let meter = hot::StepMeter {
            meter: harness_store::metering::RequestMeter::new(links.store.clone(), &attempt, delivery.epoch),
            native_fence: delivery.measure_native_finalization.then(|| links.fence.clone()),
        };
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
            res = backend.run_step_with_dispatch(attempt, cancel.clone(), delivery.dispatch.clone(),
                delivery.input_control.clone(), delivery.stable_prefix) => res?,
        };
        // A delivered next-step input is already in req; never claim it twice.
        if let Some(plan) = delivery.dispatch.take() {
            plan.confirm()?;
        }
        let failure = match collect_step(stream, meter, links.clone(), StepModelOutput::default(), false).await {
            Ok(output) => return Ok(output),
            Err(failure) => failure,
        };
        if !matches!(failure.error, ProviderError::Transport { retryable: true, .. })
            || (failure.text.is_empty() && failure.reasoning_text.is_empty() && !failure.had_calls)
            || backend.input_boundary(&req.session_id, &req.provider_id, &req.run_id) != InputBoundary::Api
            || req.thinking == ThinkingLevel::Persistent
            || delivery.input_control.fenced_state().is_none()
        {
            return Err(failure);
        }
        let Some((retry, ms)) = delays.next() else {
            return Err(failure);
        };
        eprintln!("step {}: model stream was interrupted, retry {} in {ms} ms", req.step_id, retry + 1);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StepFailure { error: ProviderError::Cancelled, ..failure }),
            _ = tokio::time::sleep(Duration::from_millis(ms)) => {},
        }
        backend.discard_step_output(&req.run_id, &failure.text, &failure.reasoning_text);
        links.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
        attempt = PreparedRequest::clone(&req);
        // Meter each wire attempt separately, without advancing the actor's tool loop.
        attempt.step_id = StepId(format!("{}-retry-{}", req.step_id.as_str(), retry + 1));
    }
}
