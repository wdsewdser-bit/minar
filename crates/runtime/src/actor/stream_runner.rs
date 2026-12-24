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
        let (ignored_observations, _) = mpsc::channel(1);
        let output = collect_step(
            stream,
            cancel.clone(),
            meter,
            None,
            None,
            Default::default(),
            clock,
            ignored_observations,
            FenceSlot::default(),
            StepModelOutput::default(),
            false,
        )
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

pub(super) async fn execute_backend_step<B: RuntimeBackend>(
    backend: Arc<B>,
    req: Arc<PreparedRequest>,
    cancel: CancellationToken,
    store: Option<Arc<Store>>,
    epoch: u64,
    bg_context_sink: Option<Arc<std::sync::atomic::AtomicU64>>,
    context_sample: Arc<std::sync::atomic::AtomicU64>,
    dispatch: Option<Arc<crate::StepDispatch>>,
    input_control: Arc<crate::TurnInputControl>,
    clock: Arc<dyn Clock>,
    cache_observations: mpsc::Sender<CacheRequestObservation>,
    fence: FenceSlot,
    measure_native_finalization: bool,
    cache_rebuild: bool,
    stable_prefix: Option<StableDeveloperPrefix>,
) -> Result<StepModelOutput, StepFailure> {
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled.into());
    }
    if cache_rebuild && req.thinking != ThinkingLevel::Persistent {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
            _ = backend.at_cache_rebuild(&req.provider_id) => {},
        }
    }

    // The HTTP adapter retries opening the stream. Only retry *after* output here,
    // before the actor can admit any of this attempt's tools. Never replay a CLI turn.
    let mut delays = [250, 750].into_iter().enumerate();
    let mut dispatch = dispatch;
    let mut attempt = PreparedRequest::clone(&req);
    loop {
        let meter = hot::StepMeter {
            meter: harness_store::metering::RequestMeter::new(store.clone(), &attempt, epoch),
            native_fence: measure_native_finalization.then(|| fence.clone()),
        };
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
            res = backend.run_step_with_dispatch(attempt, cancel.clone(), dispatch.clone(),
                input_control.clone(), stable_prefix) => res?,
        };
        // A delivered next-step input is already in req; never claim it twice.
        if let Some(plan) = dispatch.take() {
            plan.confirm()?;
        }
        let failure = match collect_step(
            stream,
            cancel.clone(),
            meter,
            store.clone(),
            bg_context_sink.clone(),
            context_sample.clone(),
            clock.clone(),
            cache_observations.clone(),
            fence.clone(),
            StepModelOutput::default(),
            false,
        )
        .await
        {
            Ok(output) => return Ok(output),
            Err(failure) => failure,
        };
        if !matches!(failure.error, ProviderError::Transport { retryable: true, .. })
            || (failure.text.is_empty() && failure.reasoning_text.is_empty() && !failure.had_calls)
            || backend.input_boundary(&req.session_id, &req.provider_id, &req.run_id) != InputBoundary::Api
            || req.thinking == ThinkingLevel::Persistent
            || input_control.fenced_state().is_none()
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
        context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
        attempt = PreparedRequest::clone(&req);
        // Meter each wire attempt separately, without advancing the actor's tool loop.
        attempt.step_id = StepId(format!("{}-retry-{}", req.step_id.as_str(), retry + 1));
    }
}

pub(super) async fn collect_step(
    mut stream: ModelStream,
    cancel: CancellationToken,
    mut meter: hot::StepMeter,
    store: Option<Arc<Store>>,
    bg_context_sink: Option<Arc<std::sync::atomic::AtomicU64>>,
    context_sample: Arc<std::sync::atomic::AtomicU64>,
    clock: Arc<dyn Clock>,
    cache_observations: mpsc::Sender<CacheRequestObservation>,
    fence: FenceSlot,
    initial: StepModelOutput,
    mut has_usage_checkpoints: bool,
) -> Result<StepModelOutput, StepFailure> {
    let StepModelOutput {
        mut text,
        mut final_window_text_start,
        mut reasoning_text,
        mut native_items,
        mut tool_calls,
        mut last_usage,
        mut observed_request_usage,
        mut request_cache_reads,
        mut finished_normally,
        mut batch_boundary_end,
        mut truncated,
        mut safety_blocked,
    } = initial;

    loop {
        let next_item = tokio::select! {
            biased;
            _ = cancel.cancelled() => Some(Err(ProviderError::Cancelled)),
            item = poll_fn(|cx| stream.as_mut().poll_next(cx)) => item,
        };

        match next_item {
            Some(Ok(ModelEvent::TextDelta { text: chunk })) => text.push_str(&chunk),
            Some(Ok(ModelEvent::ReasoningDelta { text: chunk })) => reasoning_text.push_str(&chunk),
            Some(Ok(ModelEvent::ThinkingProgress { .. })) => {}
            Some(Ok(ModelEvent::NativeItemCaptured { item })) => {
                if matches!(item.backend.as_str(), "claude-bridge" | "native-keeper") && item.kind == "keeper_fence" {
                    let Some(deploy_id) = item.payload["deploy_id"].as_u64() else {
                        return Err(
                            ProviderError::Protocol { message: "keeper fence lacks a deployment id".into() }.into()
                        );
                    };
                    // If the WAL write failed, the host will see no eligible fence and must
                    // abandon this deployment. Do not end the model turn for a storage error.
                    if meter.pause_at_fence().is_err() {
                        continue;
                    }
                    let snapshot = hot::FencedStep {
                        identity: meter.handoff_identity(),
                        backend: item.payload,
                        output: StepModelOutput {
                            text: text.clone(),
                            final_window_text_start,
                            reasoning_text: reasoning_text.clone(),
                            native_items: native_items.clone(),
                            tool_calls: tool_calls.clone(),
                            last_usage: last_usage.clone(),
                            observed_request_usage,
                            request_cache_reads,
                            finished_normally,
                            batch_boundary_end,
                            truncated: truncated.clone(),
                            safety_blocked,
                        },
                        meter_usage: meter.usage.clone(),
                        partial: meter.usage_is_partial,
                        actual_model: meter.actual_model.clone(),
                        has_usage_checkpoints,
                    };
                    let wake = fence.park(deploy_id, snapshot);
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
                        disposition = wake => if !matches!(disposition, Ok(hot::Disposition::Resume)) {
                            return Err(ProviderError::Cancelled.into());
                        },
                    }
                    meter.resume_after_fence(store.clone());
                    continue;
                }
                if item.kind == "response_observation" {
                    meter.observe_response(
                        &item.payload,
                        tool_calls.iter().map(|call| (call.call_id.as_str(), call.name.as_str())),
                    );
                    continue; // Measurement metadata never enters the model history.
                }
                if item.kind == "request_backend" {
                    meter.observe_effective_route(&item.payload);
                }
                if item.backend == "chatgpt" && item.kind == "metering_account" {
                    meter.observe_effective_account(item.payload["account_ref"].as_str());
                    continue; // Do not attach account metadata to conversation history.
                }
                if item.kind == "actual_model" {
                    meter.actual_model = item.payload["model"].as_str().map(str::to_owned);
                }
                if item.backend == "responses" && item.kind == "service_tier" {
                    if let Some(tier) = item.payload["service_tier"].as_str() {
                        meter.service_tier = Some(tier.to_owned());
                    }
                    meter.requested_service_tier = item.payload["requested_service_tier"].as_str().map(str::to_owned);
                }
                if item.backend == "claude-bridge" && item.kind == "window_handoff" {
                    // Keep public history intact, but only the latest native window can give the final report.
                    final_window_text_start = text.len();
                    context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
                    // Signed native thinking blocks cannot be carried into a different session.
                    native_items.retain(|previous: &harness_types::NativeItem| {
                        !matches!(previous.kind.as_str(), "thinking" | "redacted_thinking")
                    });
                }
                native_items.push(item);
            }
            Some(Ok(ModelEvent::Usage { usage })) => {
                last_usage = Some(match last_usage.take() {
                    None => usage,
                    Some(prev) => TokenUsage {
                        input_tokens: prev.input_tokens.max(usage.input_tokens),
                        output_tokens: prev.output_tokens.max(usage.output_tokens),
                        cache_read_tokens: prev.cache_read_tokens.max(usage.cache_read_tokens),
                        cache_write_tokens: prev.cache_write_tokens.max(usage.cache_write_tokens),
                        reasoning_tokens: match (prev.reasoning_tokens, usage.reasoning_tokens) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        },
                        cache_write_known: prev.cache_write_known || usage.cache_write_known,
                        cache_write_5m_tokens: usage.cache_write_5m_tokens.or(prev.cache_write_5m_tokens),
                        cache_write_1h_tokens: usage.cache_write_1h_tokens.or(prev.cache_write_1h_tokens),
                        cache_write_30m_tokens: usage.cache_write_30m_tokens.or(prev.cache_write_30m_tokens),
                        cache_write_12h_tokens: usage.cache_write_12h_tokens.or(prev.cache_write_12h_tokens),
                        quota_bucket_id: usage.quota_bucket_id.or(prev.quota_bucket_id),
                    },
                });
                if let (Some(sink), Some(usage)) = (&bg_context_sink, &last_usage) {
                    let sample = context_sample.load(std::sync::atomic::Ordering::Relaxed);
                    sink.store(
                        if sample > 0 { sample } else { compute_handoff_input_usage(usage).total_input_tokens },
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                let changed = meter.usage_is_partial || meter.usage != last_usage;
                meter.usage = last_usage.clone();
                meter.usage_is_partial = false;
                if has_usage_checkpoints && changed {
                    meter.checkpoint();
                }
                // For API/non-bridge providers that do not emit per-subrequest RequestCacheUsage,
                // report the step's live usage immediately so cache_keepalive status & remaining TTL
                // refresh in real time during multi-step turns (never lagging on a stale pre-turn timestamp).
                if !observed_request_usage {
                    if let Some(merged) = &last_usage {
                        if merged.cache_read_tokens > 0 || merged.cache_write_tokens > 0 || merged.input_tokens > 0 {
                            let identity = native_items.iter().find(|item| item.kind == "request_backend").cloned();
                            let observation = CacheRequestObservation {
                                at: crate::clock_util::now(clock.as_ref()),
                                read: merged.cache_read_tokens,
                                write: merged.cache_write_tokens,
                                input_tokens: merged.input_tokens,
                                from_step_usage: true,
                                identity,
                            };
                            let _ = cache_observations.send(observation).await;
                        }
                    }
                }
            }
            Some(Ok(ModelEvent::ContextSnapshot { input_tokens })) => {
                if input_tokens > 0 {
                    context_sample.store(input_tokens, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Some(Ok(ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens })) => {
                // Timestamp the per-request sample before handing it back to the actor.
                let at = crate::clock_util::now(clock.as_ref());
                let identity = if observed_request_usage {
                    None
                } else {
                    native_items.iter().find(|item| item.kind == "request_backend").cloned()
                };
                observed_request_usage = true;
                request_cache_reads =
                    Some((request_cache_reads.map_or(cache_read_tokens, |(first, _)| first), cache_read_tokens));
                let sample = context_sample.load(std::sync::atomic::Ordering::Relaxed);
                let observation = CacheRequestObservation {
                    at,
                    read: cache_read_tokens,
                    write: cache_write_tokens,
                    input_tokens: sample.saturating_sub(cache_read_tokens).saturating_sub(cache_write_tokens),
                    from_step_usage: false,
                    identity,
                };
                let _ = cache_observations.send(observation).await;
            }
            Some(Ok(ModelEvent::PartialUsage { usage })) => {
                // PartialUsage sums every request in the turn (claude bridge), so it is
                // cumulative input, not the current context. Only the per-request
                // ContextSnapshot sample may feed the behavior gate; otherwise leave the sink.
                if let (Some(sink), Some(tokens)) = (
                    &bg_context_sink,
                    partial_usage_gate_context(context_sample.load(std::sync::atomic::Ordering::Relaxed)),
                ) {
                    sink.store(tokens, std::sync::atomic::Ordering::Relaxed);
                }
                if last_usage.is_none() && meter.usage.as_ref() != Some(&usage) {
                    meter.usage = Some(usage);
                    meter.usage_is_partial = true;
                    has_usage_checkpoints = true;
                    meter.checkpoint();
                }
            }
            Some(Ok(ModelEvent::ToolCall { call_id, name, input })) => {
                tool_calls.push(CollectedToolCall { call_id, name, input });
            }
            Some(Ok(ModelEvent::Finished { finish_reason, native_finish_reason })) => {
                batch_boundary_end = native_finish_reason.as_deref() == Some("harness_batch_boundary_end");
                finished_normally = matches!(finish_reason.as_str(), "stop" | "end_turn" | "stop_sequence");
                truncated = truncation_reason(&finish_reason, native_finish_reason.as_deref());
                safety_blocked = is_safety_block(&finish_reason, native_finish_reason.as_deref());
                break;
            }
            None => break,
            Some(Err(error)) => {
                return Err(StepFailure { error, text, reasoning_text, had_calls: !tool_calls.is_empty() })
            }
        }
    }

    if let Some(usage) = &last_usage {
        native_items.push(harness_types::NativeItem {
            backend: meter.effective_provider().to_owned(),
            kind: "token_usage".into(),
            payload: serde_json::json!(usage),
        });
    }
    Ok(StepModelOutput {
        native_items,
        text,
        final_window_text_start,
        reasoning_text,
        tool_calls,
        last_usage,
        observed_request_usage,
        request_cache_reads,
        finished_normally,
        batch_boundary_end,
        truncated,
        safety_blocked,
    })
}

#[cfg(test)]
mod partial_usage_gate_tests {
    use super::partial_usage_gate_context;

    #[test]
    fn cumulative_partial_usage_without_sample_does_not_feed_gate() {
        // No per-request sample yet: cumulative input must not reach the gate sink.
        assert_eq!(partial_usage_gate_context(0), None);
    }

    #[test]
    fn current_context_sample_feeds_gate_even_when_cumulative_is_larger() {
        // Low current context (20k) stays below the 60k/90k gate thresholds.
        assert_eq!(partial_usage_gate_context(20_000), Some(20_000));
        // High current context still crosses them.
        assert!(partial_usage_gate_context(95_000).is_some_and(|t| t >= 90_000));
    }
}
